// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Repository tests over throwaway databases (`setu-testkit::TestDb`),
//! plan Task 5. Each test gets its own database, so tests run in
//! parallel safely.

use std::collections::HashSet;
use std::time::Duration;

use setu_common::{ErrorCode, Sealer};
use setu_db::{
    CreateError, Db, JoinError, JoinInput, LimitsChange, NewPlan, NewSite, SiteLimits, WaitError,
    LIMITS_JOB,
};
use setu_proto::{Command, CommandResult, EnvVar};
use setu_testkit::TestDb;

async fn test_db() -> (TestDb, Db) {
    let test_db = TestDb::new().await;
    let db = Db::new(test_db.pool.clone());
    (test_db, db)
}

fn sealer() -> Sealer {
    let key = setu_common::config::SecretKey::from_hex(&"ab".repeat(32)).expect("key");
    Sealer::new(&key)
}

fn join_input(nonce: &str, memory_mb: i64) -> JoinInput {
    JoinInput {
        nonce: nonce.to_string(),
        hostname: "web1".to_string(),
        public_ip: None,
        arch: "x86_64".to_string(),
        os: "linux".to_string(),
        cpu_cores: 4,
        memory_mb,
        disk_mb: 102_400,
    }
}

async fn exec(test: &TestDb, sql: &str, id: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
        .bind(id)
        .execute(&test.pool)
        .await
        .expect(sql);
}

/// A joined (hence online) server with `memory_mb`.
async fn online_server(db: &Db, memory_mb: i64, is_control_plane: bool) -> setu_db::Server {
    let (_, join_token) = db
        .servers()
        .create_pending("web", is_control_plane)
        .await
        .expect("create pending");
    db.servers()
        .join(&join_token, &join_input("n", memory_mb), &sealer())
        .await
        .expect("join")
        .0
}

/// App "hello" 0.1.0 plus a plan of `memory_mb`; returns the plan id.
async fn catalogue(db: &Db, memory_mb: i32) -> String {
    db.apps()
        .publish_version(&serde_json::json!({
            "app": {"id": "hello", "name": "hello", "version": "0.1.0"}
        }))
        .await
        .expect("upsert app version");
    db.plans()
        .create(&NewPlan {
            name: format!("p{memory_mb}"),
            memory_mb,
            cpu_percent: 100,
            disk_mb: 1024,
            allowed_app_ids: None,
        })
        .await
        .expect("plan")
        .id
}

fn new_site(server_id: Option<&str>, plan_id: &str, domain: &str) -> NewSite {
    NewSite {
        name: domain.to_string(),
        app_id: "hello".to_string(),
        app_version: "0.1.0".to_string(),
        server_id: server_id.map(str::to_string),
        plan_id: plan_id.to_string(),
        domain: domain.to_string(),
        owner_email: "owner@example.com".to_string(),
        env_sealed: serde_json::json!([]),
    }
}

async fn site(db: &Db) -> setu_db::Site {
    let server = online_server(db, 100_000, false).await;
    let plan = catalogue(db, 512).await;
    db.sites()
        .create(&new_site(Some(&server.id), &plan, "a.example.com"))
        .await
        .expect("create site")
}

const PW: &str = "pw-SECRET-1";
const ENV_SECRET: &str = "env-SECRET-2";
const ROUTE_HASH: &str = "$2b$12$route-SECRET-3";

fn secret_commands() -> [Command; 3] {
    [
        Command::CreateDatabase {
            db: "site_abcd1234".to_string(),
            role: "site_abcd1234".to_string(),
            password: PW.to_string(),
        },
        Command::WriteEnv {
            site: "abcd1234".to_string(),
            env: vec![EnvVar {
                name: "TOKEN".to_string(),
                value: ENV_SECRET.to_string(),
                secret: true,
                once: false,
            }],
        },
        Command::SetRoute {
            site_short_id: "abcd1234".to_string(),
            domain: "example.com".to_string(),
            port: 20001,
            basic_auth: Some(setu_proto::BasicAuth {
                username: "alice".to_string(),
                password_hash: ROUTE_HASH.to_string(),
            }),
            www_redirect: true,
            force_reload: false,
            aliases: vec![],
            noindex: false,
        },
    ]
}

/// The stored command JSON holds neither secret, and the secret fields
/// are present but null.
async fn assert_redacted(db: &Db, id: &str) {
    let row = db.commands().get(id).await.expect("row");
    let text = row.command.to_string();
    assert!(
        !text.contains(PW) && !text.contains(ENV_SECRET) && !text.contains(ROUTE_HASH),
        "secret survived: {}",
        row.status
    );
    match row.command["kind"].as_str() {
        Some("create_database") => assert!(row.command["password"].is_null()),
        Some("write_env") => assert!(row.command["env"][0]["value"].is_null()),
        Some("set_route") => {
            assert!(row.command["basic_auth"]["password_hash"].is_null());
            assert_eq!(row.command["basic_auth"]["username"], "alice");
        }
        other => panic!("unexpected kind {other:?}"),
    }
    // The SQL function and proto's agent-side `redact()` agree exactly.
    let original = secret_commands()
        .into_iter()
        .find(|c| Some(c.kind()) == row.command["kind"].as_str())
        .expect("known command");
    assert_eq!(
        row.command,
        original.redact(),
        "SQL and proto redaction differ"
    );
}

fn result(id: &str, ok: bool) -> CommandResult {
    CommandResult {
        id: id.to_string(),
        ok,
        output: serde_json::json!({}),
        log: String::new(),
        error: None,
    }
}

const TTL: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------- sessions

#[tokio::test]
async fn session_round_trip_and_sliding_expiry() {
    let (test, db) = test_db().await;
    let op = db
        .operators()
        .create("Owner@Example.com", "argon2:hash", "owner")
        .await
        .unwrap();
    assert_eq!(op.email, "owner@example.com");
    let cookie = db.sessions().create(&op.id).await.unwrap();
    assert_eq!(cookie.len(), 43, "32 bytes base64url without padding");

    let (session, who) = db.sessions().load(&cookie).await.unwrap().expect("loads");
    assert_eq!(who.id, op.id);
    assert_ne!(session.id_hash, cookie, "only the hash is stored");
    let week = chrono::Duration::days(7);
    assert!(session.expires_at > chrono::Utc::now() + week - chrono::Duration::minutes(1));

    // Last refreshed 30 minutes ago: not refreshed yet.
    exec(
        &test,
        "UPDATE sessions SET expires_at = now() + interval '7 days' - interval '30 minutes' WHERE operator_id = $1",
        &op.id,
    )
    .await;
    let (s, _) = db.sessions().load(&cookie).await.unwrap().unwrap();
    assert!(s.expires_at < chrono::Utc::now() + week - chrono::Duration::minutes(29));

    // Last refreshed 2 hours ago: the expiry slides to 7 days again.
    exec(
        &test,
        "UPDATE sessions SET expires_at = now() + interval '7 days' - interval '2 hours' WHERE operator_id = $1",
        &op.id,
    )
    .await;
    let (s, _) = db.sessions().load(&cookie).await.unwrap().unwrap();
    assert!(s.expires_at > chrono::Utc::now() + week - chrono::Duration::minutes(1));

    // Garbage and unknown cookies are None, not errors.
    assert!(db.sessions().load("not base64!").await.unwrap().is_none());
    let other = db.sessions().create(&op.id).await.unwrap();
    db.sessions().destroy(&other).await.unwrap();
    assert!(db.sessions().load(&other).await.unwrap().is_none());

    // Expired: gone, and purged.
    exec(
        &test,
        "UPDATE sessions SET expires_at = now() - interval '1 second' WHERE operator_id = $1",
        &op.id,
    )
    .await;
    assert!(db.sessions().load(&cookie).await.unwrap().is_none());
    assert_eq!(db.sessions().purge_expired().await.unwrap(), 1);
}

#[tokio::test]
async fn password_change_destroys_sessions() {
    let (_test, db) = test_db().await;
    let a = db
        .operators()
        .create("a@x.io", "h1", "owner")
        .await
        .unwrap();
    let b = db
        .operators()
        .create("b@x.io", "h1", "viewer")
        .await
        .unwrap();
    let a1 = db.sessions().create(&a.id).await.unwrap();
    let a2 = db.sessions().create(&a.id).await.unwrap();
    let b1 = db.sessions().create(&b.id).await.unwrap();

    db.operators().set_password_hash(&a.id, "h2").await.unwrap();

    assert!(db.sessions().load(&a1).await.unwrap().is_none());
    assert!(db.sessions().load(&a2).await.unwrap().is_none());
    assert!(db.sessions().load(&b1).await.unwrap().is_some());
    let a = db.operators().by_id(&a.id).await.unwrap().unwrap();
    assert_eq!(a.password_hash, "h2");
}

// ---------------------------------------------------------------- servers

#[tokio::test]
async fn join_retry_same_nonce_returns_same_token() {
    let (_test, db) = test_db().await;
    let (pending, join_token) = db.servers().create_pending("web1", false).await.unwrap();
    assert_eq!(
        pending.status(chrono::Utc::now()),
        setu_db::ServerStatus::Pending
    );
    let (server, t1) = db
        .servers()
        .join(&join_token, &join_input("nonce-1", 4096), &sealer())
        .await
        .expect("first join");
    assert!(t1.starts_with("setu_srv_"));
    assert_eq!(
        server.status(chrono::Utc::now()),
        setu_db::ServerStatus::Online
    );
    assert!(server
        .join_token_sealed
        .as_deref()
        .is_some_and(|s| !s.contains(&t1)));

    let (again, t2) = db
        .servers()
        .join(&join_token, &join_input("nonce-1", 4096), &sealer())
        .await
        .expect("retry with the same nonce");
    assert_eq!(t1, t2);
    assert_eq!(again.id, server.id);
    let authed = db.servers().by_token(&t1).await.unwrap().expect("by token");
    assert_eq!(authed.id, server.id);
}

#[tokio::test]
async fn join_retry_different_nonce_is_refused() {
    let (_test, db) = test_db().await;
    let (_, join_token) = db.servers().create_pending("web1", false).await.unwrap();
    db.servers()
        .join(&join_token, &join_input("nonce-1", 4096), &sealer())
        .await
        .expect("first join");
    let err = db
        .servers()
        .join(&join_token, &join_input("nonce-2", 4096), &sealer())
        .await
        .expect_err("different nonce");
    assert!(matches!(err, JoinError::NonceMismatch), "{err:?}");
    assert!(matches!(
        db.servers()
            .join("setu_join_bogus", &join_input("nonce-1", 1), &sealer())
            .await,
        Err(JoinError::Unknown)
    ));
}

#[tokio::test]
async fn join_token_expires() {
    let (test, db) = test_db().await;
    // Never used, past its hour.
    let (pending, join_token) = db.servers().create_pending("web1", false).await.unwrap();
    exec(
        &test,
        "UPDATE servers SET join_expires_at = now() - interval '1 second' WHERE id = $1",
        &pending.id,
    )
    .await;
    let err = db
        .servers()
        .join(&join_token, &join_input("n", 4096), &sealer())
        .await
        .expect_err("expired");
    assert!(matches!(err, JoinError::Expired), "{err:?}");

    // Used, and the 60 s retry window has passed: refused, sealed token nulled.
    let (pending, join_token) = db.servers().create_pending("web2", false).await.unwrap();
    db.servers()
        .join(&join_token, &join_input("n", 4096), &sealer())
        .await
        .unwrap();
    exec(
        &test,
        "UPDATE servers SET joined_at = now() - interval '61 seconds' WHERE id = $1",
        &pending.id,
    )
    .await;
    let err = db
        .servers()
        .join(&join_token, &join_input("n", 4096), &sealer())
        .await
        .expect_err("window passed");
    assert!(matches!(err, JoinError::Expired), "{err:?}");
    let row = db.servers().get(&pending.id).await.unwrap();
    assert!(row.join_token_sealed.is_none());
}

#[tokio::test]
async fn heartbeat_reports_boot_change_and_keeps_own_metrics() {
    let (_test, db) = test_db().await;
    let site = site(&db).await;
    let metric = |short_id: &str| setu_proto::SiteMetric {
        short_id: short_id.to_string(),
        at: chrono::Utc::now(),
        cpu_seconds: 1.5,
        memory_bytes: 10,
        disk_bytes: 20,
    };
    let hb = |boot: &'static str, m: &'static [setu_proto::SiteMetric]| setu_db::HeartbeatInput {
        agent_version: "0.1.0",
        boot_id: Some(boot),
        load1: 0.25,
        mem_free_mb: 512,
        disk_free_mb: 4096,
        metrics: m,
    };
    let metrics: &'static [setu_proto::SiteMetric] =
        Box::leak(vec![metric(&site.short_id), metric("zzzz9999")].into_boxed_slice());
    let first = db
        .servers()
        .heartbeat(&site.server_id, &hb("b1", metrics))
        .await
        .unwrap();
    assert!(first.boot_changed, "no boot id stored yet");
    let stored = db.servers().get(&site.server_id).await.unwrap();
    assert_eq!(
        (stored.load1, stored.mem_free_mb, stored.disk_free_mb),
        (Some(0.25), Some(512), Some(4096)),
        "heartbeat stores the load figures"
    );
    let same = db
        .servers()
        .heartbeat(&site.server_id, &hb("b1", &[]))
        .await
        .unwrap();
    assert!(!same.boot_changed);
    let changed = db
        .servers()
        .heartbeat(&site.server_id, &hb("b2", &[]))
        .await
        .unwrap();
    assert!(changed.boot_changed);
    let latest = db
        .metrics()
        .latest_for_site(&site.id)
        .await
        .unwrap()
        .expect("metric");
    assert_eq!(latest.memory_bytes, 10);
    assert!(db
        .metrics()
        .latest_for_site("foreign")
        .await
        .unwrap()
        .is_none());
}

// ---------------------------------------------------------------- sites

#[tokio::test]
async fn create_site_allocates_distinct_ports_under_concurrency() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 1_000_000, false).await;
    let plan = catalogue(&db, 64).await;
    let mut tasks = Vec::new();
    for i in 0..20 {
        let db = db.clone();
        let plan = plan.clone();
        // Half name the server, half let `create` pick it.
        let server_id = (i % 2 == 0).then(|| server.id.clone());
        tasks.push(tokio::spawn(async move {
            db.sites()
                .create(&new_site(
                    server_id.as_deref(),
                    &plan,
                    &format!("s{i}.example.com"),
                ))
                .await
        }));
    }
    let mut ports = HashSet::new();
    let mut shorts = HashSet::new();
    for t in tasks {
        let site = t.await.unwrap().expect("create under concurrency");
        assert_eq!(site.server_id, server.id);
        assert_eq!(site.db_name, format!("site_{}", site.short_id));
        assert_eq!(site.db_role, site.db_name);
        assert!(setu_common::is_short_id(&site.short_id));
        ports.insert(site.port);
        shorts.insert(site.short_id);
    }
    assert_eq!(ports.len(), 20);
    assert_eq!(shorts.len(), 20);
    assert_eq!(
        ports,
        (20000..20020).collect::<HashSet<i32>>(),
        "lowest free ports"
    );
}

#[tokio::test]
async fn create_site_refuses_over_85_percent() {
    let (_test, db) = test_db().await;
    // 85 % of 2000 = 1700. Each site costs 512 + 256.
    let server = online_server(&db, 2000, false).await;
    let plan = catalogue(&db, 512).await;
    let s = |d: &str| new_site(Some(&server.id), &plan, d);
    db.sites()
        .create(&s("a.example.com"))
        .await
        .expect("768 ≤ 1700");
    db.sites()
        .create(&s("b.example.com"))
        .await
        .expect("1280 ≤ 1700");
    let err = db
        .sites()
        .create(&s("c.example.com"))
        .await
        .expect_err("1792 > 1700");
    assert!(matches!(err, CreateError::NoCapacity), "{err:?}");
    // Auto-pick sees the same rule.
    let err = db
        .sites()
        .create(&new_site(None, &plan, "d.example.com"))
        .await
        .expect_err("no server fits");
    assert!(matches!(err, CreateError::NoCapacity), "{err:?}");
}

#[tokio::test]
#[allow(clippy::similar_names)] // reviewed: kept as-is (R150)
async fn create_site_counts_control_plane_overhead() {
    let (_test, db) = test_db().await;
    let cp = online_server(&db, 2000, true).await;
    let plain = online_server(&db, 2000, false).await;
    let plan = catalogue(&db, 512).await;
    for (server, domain) in [(&cp, "a.example.com"), (&plain, "b.example.com")] {
        db.sites()
            .create(&new_site(Some(&server.id), &plan, domain))
            .await
            .expect("first site fits both");
    }
    // Second site: 512 + 512 + 256 = 1280 ≤ 1700 on the plain server,
    // + 512 control-plane overhead = 1792 > 1700 on the control plane's.
    let err = db
        .sites()
        .create(&new_site(Some(&cp.id), &plan, "c.example.com"))
        .await
        .expect_err("control plane full");
    assert!(matches!(err, CreateError::NoCapacity), "{err:?}");
    // Auto-pick skips the control plane's server: only the plain server
    // fits (1280 there, 1792 on the control plane's), so the overhead rule
    // decides, not the order of equal free memory.
    let picked = db
        .sites()
        .create(&new_site(None, &plan, "d.example.com"))
        .await
        .expect("plain server has room");
    assert_eq!(picked.server_id, plain.id);
}

#[tokio::test]
async fn create_site_rejects_duplicate_domain() {
    let (test, db) = test_db().await;
    let site = site(&db).await;
    let err = db
        .sites()
        .create(&new_site(
            Some(&site.server_id),
            &site.plan_id,
            "a.example.com",
        ))
        .await
        .expect_err("duplicate");
    assert!(matches!(err, CreateError::DomainTaken), "{err:?}");
    assert!(db
        .sites()
        .by_domain_excluding("a.example.com", &site.id)
        .await
        .unwrap()
        .is_none());

    // Cordoned and offline servers refuse too.
    db.servers()
        .set_cordoned(&site.server_id, true)
        .await
        .unwrap();
    let err = db
        .sites()
        .create(&new_site(
            Some(&site.server_id),
            &site.plan_id,
            "b.example.com",
        ))
        .await
        .expect_err("cordoned");
    assert!(matches!(err, CreateError::Cordoned), "{err:?}");
    db.servers()
        .set_cordoned(&site.server_id, false)
        .await
        .unwrap();
    exec(
        &test,
        "UPDATE servers SET last_seen_at = now() - interval '5 minutes' WHERE id = $1",
        &site.server_id,
    )
    .await;
    let err = db
        .sites()
        .create(&new_site(
            Some(&site.server_id),
            &site.plan_id,
            "b.example.com",
        ))
        .await
        .expect_err("offline");
    assert!(matches!(err, CreateError::ServerOffline), "{err:?}");
    let err = db
        .sites()
        .create(&new_site(None, &site.plan_id, "b.example.com"))
        .await
        .expect_err("nothing online");
    assert!(matches!(err, CreateError::NoServer), "{err:?}");
    let err = db
        .servers()
        .delete(&site.server_id)
        .await
        .expect_err("has sites");
    assert_eq!(err.code, ErrorCode::Conflict);
}

// ---------------------------------------------------------------- jobs

#[tokio::test]
async fn claim_skips_locked_and_reclaims_expired_lease() {
    let (test, db) = test_db().await;
    let lease = Duration::from_secs(60);
    let j1 = db
        .jobs()
        .enqueue("backup_site", None, None, None)
        .await
        .unwrap();
    let j2 = db
        .jobs()
        .enqueue("backup_site", None, None, None)
        .await
        .unwrap();

    // Another transaction holds j1's row lock: claim skips it.
    let mut tx = test.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(&j1.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let got = db.jobs().claim("w1", lease).await.unwrap().expect("j2");
    assert_eq!(got.id, j2.id);
    tx.rollback().await.unwrap();

    let got = db.jobs().claim("w1", lease).await.unwrap().expect("j1");
    assert_eq!(got.id, j1.id);
    assert_eq!(got.locked_by.as_deref(), Some("w1"));
    assert!(
        db.jobs().claim("w2", lease).await.unwrap().is_none(),
        "leases held"
    );

    // w1 died: its lease runs out and w2 reclaims the job.
    exec(
        &test,
        "UPDATE jobs SET locked_until = now() - interval '1 second' WHERE id = $1",
        &j1.id,
    )
    .await;
    let got = db
        .jobs()
        .claim("w2", lease)
        .await
        .unwrap()
        .expect("reclaimed");
    assert_eq!(got.id, j1.id);
    assert_eq!(got.attempts, 2);
    assert!(!db.jobs().renew(&j1.id, "w1", lease).await.unwrap());
    assert!(db.jobs().renew(&j1.id, "w2", lease).await.unwrap());

    db.jobs().set_step(&j1.id, "w2", "install").await.unwrap();
    assert_eq!(
        db.jobs().get_step(&j1.id).await.unwrap().as_deref(),
        Some("install")
    );
    let done = db.jobs().finish(&j1.id, "w2", true, None).await.unwrap();
    assert_eq!(done.status, "done");
    assert!(done.locked_by.is_none());
}

/// Only the lease holder may write a job's log, step cursor, payload or
/// final status: a runner that lost its lease (another runner reclaimed
/// the job) must not overwrite the new owner's work (M2).
#[tokio::test]
async fn finish_requires_lease_holder() {
    let (test, db) = test_db().await;
    let lease = Duration::from_secs(60);
    let job = db
        .jobs()
        .enqueue("delete_backup", None, None, None)
        .await
        .unwrap();
    db.jobs()
        .claim("w1", lease)
        .await
        .unwrap()
        .expect("claimed");
    exec(
        &test,
        "UPDATE jobs SET locked_until = now() - interval '1 second' WHERE id = $1",
        &job.id,
    )
    .await;
    db.jobs()
        .claim("w2", lease)
        .await
        .unwrap()
        .expect("reclaimed");

    // w1 lost the lease: every write is refused and changes nothing.
    assert!(!db
        .jobs()
        .append_log(&job.id, "w1", "stale\n")
        .await
        .unwrap());
    let err = db.jobs().set_step(&job.id, "w1", "late").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let err = db
        .jobs()
        .set_payload(&job.id, "w1", &serde_json::json!({"x": 1}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let err = db
        .jobs()
        .finish(&job.id, "w1", false, Some("stale"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let row = db.jobs().get(&job.id).await.unwrap();
    assert_eq!(row.status, "running");
    assert_eq!(row.locked_by.as_deref(), Some("w2"));
    assert_eq!(row.log, "");
    assert!(row.payload.get("step").is_none());

    // w2 holds it: its writes land.
    assert!(db.jobs().append_log(&job.id, "w2", "mine\n").await.unwrap());
    db.jobs().set_step(&job.id, "w2", "go").await.unwrap();
    let done = db.jobs().finish(&job.id, "w2", true, None).await.unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(done.log, "mine\n");
    // A finished job takes no further writes, even from its last holder.
    assert!(!db
        .jobs()
        .append_log(&job.id, "w2", "after\n")
        .await
        .unwrap());
    // A missing job is still not_found.
    let err = db
        .jobs()
        .finish("nope", "w2", true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn enqueue_second_active_job_for_site_is_conflict() {
    let (_test, db) = test_db().await;
    let site = site(&db).await;
    let first = db
        .jobs()
        .enqueue(
            "provision_site",
            Some(&site.id),
            Some(&site.server_id),
            None,
        )
        .await
        .unwrap();
    let err = db
        .jobs()
        .enqueue("backup_site", Some(&site.id), Some(&site.server_id), None)
        .await
        .expect_err("second active job");
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(
        db.jobs()
            .active_for_site(&site.id)
            .await
            .unwrap()
            .map(|j| j.id),
        Some(first.id.clone())
    );
    db.jobs()
        .claim("w1", Duration::from_secs(60))
        .await
        .unwrap()
        .expect("claimed");
    db.jobs()
        .finish(&first.id, "w1", false, Some("boom"))
        .await
        .unwrap();
    db.jobs()
        .enqueue("backup_site", Some(&site.id), Some(&site.server_id), None)
        .await
        .expect("allowed once the first is finished");
}

// ---------------------------------------------------------------- commands

#[tokio::test]
async fn complete_nulls_secret_fields() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    for cmd in secret_commands() {
        let env = db
            .commands()
            .enqueue(&server.id, None, &cmd, TTL)
            .await
            .unwrap();
        let delivered = db
            .commands()
            .next_for(&server.id)
            .await
            .unwrap()
            .expect("delivered");
        assert_eq!(delivered.command, cmd, "the agent receives the secret");
        db.commands()
            .complete(&env.id, &result(&env.id, true))
            .await
            .unwrap();
        assert_eq!(db.commands().get(&env.id).await.unwrap().status, "done");
        assert_redacted(&db, &env.id).await;
    }
}

#[tokio::test]
async fn cancel_nulls_secret_fields() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    for cmd in secret_commands() {
        let env = db
            .commands()
            .enqueue(&server.id, None, &cmd, TTL)
            .await
            .unwrap();
        assert!(db.commands().cancel(&env.id).await.unwrap());
        assert_eq!(
            db.commands().get(&env.id).await.unwrap().status,
            "cancelled"
        );
        assert_redacted(&db, &env.id).await;
        // A late result never overwrites a cancelled row.
        db.commands()
            .complete(&env.id, &result(&env.id, true))
            .await
            .unwrap();
        assert_eq!(
            db.commands().get(&env.id).await.unwrap().status,
            "cancelled"
        );
    }
    assert!(db.commands().next_for(&server.id).await.unwrap().is_none());
}

#[tokio::test]
async fn expired_command_nulls_secret_fields() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    for cmd in secret_commands() {
        let env = db
            .commands()
            .enqueue(&server.id, None, &cmd, Duration::ZERO)
            .await
            .unwrap();
        assert!(db.commands().next_for(&server.id).await.unwrap().is_none());
        assert_eq!(db.commands().get(&env.id).await.unwrap().status, "expired");
        assert_redacted(&db, &env.id).await;
    }
    // The prune safety net redacts a stale non-terminal row too.
    let [cmd, ..] = secret_commands();
    let env = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_commands SET created_at = now() - interval '25 hours' WHERE id = $1")
        .bind(&env.id)
        .execute(db.pool())
        .await
        .unwrap();
    db.commands().prune(Duration::from_hours(48)).await.unwrap();
    assert_eq!(db.commands().get(&env.id).await.unwrap().status, "expired");
    assert_redacted(&db, &env.id).await;
}

#[tokio::test]
async fn next_for_marks_expired() {
    let (test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let start = |id: &str| Command::Start {
        site: id.to_string(),
    };
    let old = db
        .commands()
        .enqueue(&server.id, Some("abcd1234"), &start("a"), TTL)
        .await
        .unwrap();
    let live = db
        .commands()
        .enqueue(&server.id, None, &start("b"), TTL)
        .await
        .unwrap();
    exec(
        &test,
        "UPDATE agent_commands SET expires_at = now() - interval '1 second' WHERE id = $1",
        &old.id,
    )
    .await;
    let got = db
        .commands()
        .next_for(&server.id)
        .await
        .unwrap()
        .expect("live one");
    assert_eq!(got.id, live.id);
    assert_eq!(got.site_short_id, None);
    assert_eq!(db.commands().get(&live.id).await.unwrap().attempts, 1);
    assert_eq!(db.commands().get(&old.id).await.unwrap().status, "expired");
    assert_eq!(
        db.commands().get(&live.id).await.unwrap().status,
        "delivered"
    );
    assert!(matches!(
        db.commands().wait(&old.id, Duration::from_secs(1)).await,
        Err(WaitError::Expired)
    ));
}

/// S-M3: a backlog of read-only commands (a viewer's log streams) does
/// not hold up a job step queued after it; each group is oldest first.
#[tokio::test]
async fn next_for_delivers_job_commands_before_read_only_ones() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let fetch = || Command::FetchLogs {
        site: "abcd1234".to_string(),
        cursor: None,
        lines: 200,
    };
    let mut reads = Vec::new();
    for _ in 0..3 {
        let env = db
            .commands()
            .enqueue(&server.id, Some("abcd1234"), &fetch(), TTL)
            .await
            .unwrap();
        reads.push(env.id);
    }
    let stop = db
        .commands()
        .enqueue(
            &server.id,
            Some("abcd1234"),
            &Command::Stop {
                site: "abcd1234".to_string(),
            },
            TTL,
        )
        .await
        .unwrap();
    let start = db
        .commands()
        .enqueue(
            &server.id,
            Some("abcd1234"),
            &Command::Start {
                site: "abcd1234".to_string(),
            },
            TTL,
        )
        .await
        .unwrap();
    let mut order = Vec::new();
    while let Some(env) = db.commands().next_for(&server.id).await.unwrap() {
        order.push(env.id);
    }
    let mut want = vec![stop.id, start.id];
    want.extend(reads);
    assert_eq!(order, want);
}

#[tokio::test]
async fn wait_returns_cancelled() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let cmd = Command::Inventory;
    let env = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    let waiter = {
        let db = db.clone();
        let id = env.id.clone();
        tokio::spawn(async move { db.commands().wait(&id, Duration::from_secs(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    db.commands().cancel(&env.id).await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("wait returns promptly")
        .unwrap();
    assert!(matches!(res, Err(WaitError::Cancelled)), "{res:?}");

    // And a short wait on a pending command times out; a completed one
    // returns its result.
    let env = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    assert!(matches!(
        db.commands()
            .wait(&env.id, Duration::from_millis(350))
            .await,
        Err(WaitError::Timeout)
    ));
    db.commands()
        .complete(&env.id, &result(&env.id, false))
        .await
        .unwrap();
    let r = db
        .commands()
        .wait(&env.id, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(!r.ok);
}

#[tokio::test]
async fn requeue_delivered_requeues_only_delivered() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let other = online_server(&db, 4096, false).await;
    let cmd = Command::Inventory;
    let done = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    db.commands().next_for(&server.id).await.unwrap();
    db.commands()
        .complete(&done.id, &result(&done.id, true))
        .await
        .unwrap();
    let delivered = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    db.commands().next_for(&server.id).await.unwrap();
    let queued = db
        .commands()
        .enqueue(&server.id, None, &cmd, TTL)
        .await
        .unwrap();
    let elsewhere = db
        .commands()
        .enqueue(&other.id, None, &cmd, TTL)
        .await
        .unwrap();
    db.commands().next_for(&other.id).await.unwrap();

    assert_eq!(
        db.commands().requeue_delivered(&server.id).await.unwrap(),
        1
    );
    let status = |id: String| {
        let db = db.clone();
        async move { db.commands().get(&id).await.unwrap().status }
    };
    assert_eq!(status(done.id).await, "done");
    assert_eq!(status(delivered.id.clone()).await, "queued");
    assert_eq!(status(queued.id).await, "queued");
    assert_eq!(status(elsewhere.id).await, "delivered");
    let again = db
        .commands()
        .next_for(&server.id)
        .await
        .unwrap()
        .expect("redelivered");
    assert_eq!(again.id, delivered.id);
    assert_eq!(db.commands().get(&again.id).await.unwrap().attempts, 2);
}

#[tokio::test]
async fn prune_deletes_terminal_by_created_at() {
    let (test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let cmd = Command::Inventory;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let env = db
            .commands()
            .enqueue(&server.id, None, &cmd, TTL)
            .await
            .unwrap();
        ids.push(env.id);
    }
    // [0]: created 2 days ago, completed just now -> pruned (by created_at).
    // [1]: created now, done -> kept.  [2]: created 2 days ago but
    // delivered and live -> becomes expired (safety net) and is pruned.
    for id in &ids[..2] {
        db.commands().complete(id, &result(id, true)).await.unwrap();
    }
    for id in [&ids[0], &ids[2]] {
        exec(
            &test,
            "UPDATE agent_commands SET created_at = now() - interval '2 days' WHERE id = $1",
            id,
        )
        .await;
    }
    let n = db.commands().prune(Duration::from_hours(24)).await.unwrap();
    assert_eq!(n, 2);
    assert!(db.commands().get(&ids[0]).await.is_err());
    assert_eq!(db.commands().get(&ids[1]).await.unwrap().status, "done");
    assert!(db.commands().get(&ids[2]).await.is_err());
}

// ---------------------------------------------------------------- misc

#[tokio::test]
async fn settings_and_backups_round_trip() {
    let (_test, db) = test_db().await;
    assert!(db.settings().get("k").await.unwrap().is_none());
    db.settings()
        .set("k", &serde_json::json!({"a": 1}))
        .await
        .unwrap();
    db.settings()
        .set("k", &serde_json::json!({"a": 2}))
        .await
        .unwrap();
    assert_eq!(
        db.settings().get("k").await.unwrap(),
        Some(serde_json::json!({"a": 2}))
    );
    db.settings().delete("k").await.unwrap();
    assert!(db.settings().get("k").await.unwrap().is_none());
    db.settings().delete("k").await.unwrap();

    let site = site(&db).await;
    let mut scheduled = Vec::new();
    for _ in 0..3 {
        scheduled.push(db.backups().create(&site, "scheduled").await.unwrap());
    }
    let pre = db.backups().create(&site, "pre_update").await.unwrap();
    assert_eq!(pre.site_short_id, site.short_id);
    let beyond = db.backups().scheduled_beyond(&site.id, 2).await.unwrap();
    assert_eq!(beyond.len(), 1);
    sqlx::query("UPDATE backups SET taken_at = now() - interval '31 days' WHERE id = $1")
        .bind(&pre.id)
        .execute(db.pool())
        .await
        .unwrap();
    let old = db.backups().pre_older_than(30).await.unwrap();
    assert_eq!(old.iter().map(|b| &b.id).collect::<Vec<_>>(), vec![&pre.id]);
    db.backups().mark_deleted(&pre.id).await.unwrap();
    assert!(db.backups().pre_older_than(30).await.unwrap().is_empty());
    assert_eq!(db.backups().list_for_site(&site.id).await.unwrap().len(), 3);

    // Backups outlive their site.
    db.sites().delete(&site.id).await.unwrap();
    let b = db.backups().get(&scheduled[0].id).await.unwrap();
    assert!(b.site_id.is_none());
    assert_eq!(b.domain, "a.example.com");
}

#[tokio::test]
async fn delete_operator_removes_sessions_and_unknown_is_not_found() {
    let (_test, db) = test_db().await;
    let a = db
        .operators()
        .create("a@x.io", "h1", "owner")
        .await
        .unwrap();
    let b = db
        .operators()
        .create("b@x.io", "h1", "viewer")
        .await
        .unwrap();
    let b1 = db.sessions().create(&b.id).await.unwrap();

    let gone = db.operators().delete(&b.id).await.expect("delete viewer");
    assert_eq!(gone.email, "b@x.io");
    assert!(
        db.sessions().load(&b1).await.unwrap().is_none(),
        "session ended"
    );
    assert!(db.operators().by_id(&b.id).await.unwrap().is_none());
    let err = db
        .operators()
        .delete(&b.id)
        .await
        .expect_err("already gone");
    assert_eq!(err.code, ErrorCode::NotFound);
    let err = db.operators().delete(&a.id).await.expect_err("last owner");
    assert_eq!(err.code, ErrorCode::Conflict);
}

/// Review Focus 1: two owners delete each other at once; exactly one wins.
#[tokio::test]
async fn delete_operator_never_removes_the_last_owner_under_race() {
    for round in 0..5 {
        let (_test, db) = test_db().await;
        let a = db.operators().create("a@x.io", "h", "owner").await.unwrap();
        let b = db.operators().create("b@x.io", "h", "owner").await.unwrap();
        let ops = db.operators();
        let (ra, rb) = tokio::join!(ops.delete(&b.id), ops.delete(&a.id));
        assert_eq!(
            usize::from(ra.is_ok()) + usize::from(rb.is_ok()),
            1,
            "round {round}: exactly one delete succeeds"
        );
        let err = ra.err().or(rb.err()).expect("one refusal");
        assert_eq!(err.code, ErrorCode::Conflict, "round {round}");
        let owners = db.operators().list().await.unwrap();
        assert_eq!(owners.iter().filter(|o| o.role == "owner").count(), 1);
    }
}

#[tokio::test]
async fn latest_for_sites_returns_the_newest_sample_per_site() {
    let (_test, db) = test_db().await;
    let s = site(&db).await;
    let now = chrono::Utc::now();
    let sample = |at, mem: u64| setu_proto::SiteMetric {
        short_id: s.short_id.clone(),
        at,
        cpu_seconds: 1.0,
        memory_bytes: mem,
        disk_bytes: 7 << 20,
    };
    db.metrics()
        .insert_batch(
            &s.server_id,
            &[
                sample(now - chrono::Duration::minutes(2), 1 << 20),
                sample(now, 3 << 20),
            ],
        )
        .await
        .unwrap();

    let map = db
        .metrics()
        .latest_for_sites(&[s.id.clone(), "no-such-site".to_string()])
        .await
        .unwrap();
    assert_eq!(map.len(), 1, "sites without samples are absent");
    assert_eq!(map[&s.id].memory_bytes, 3 << 20, "the newest sample");
    assert!(db.metrics().latest_for_sites(&[]).await.unwrap().is_empty());
}

/// The query the repo replaced (kept here as the reference semantics).
const OLD_LATEST_SQL: &str = "SELECT DISTINCT ON (site_id) site_id, at, cpu_seconds, \
     memory_bytes, disk_bytes FROM site_metrics WHERE site_id = ANY($1) \
     ORDER BY site_id, at DESC";

/// The shape of `Metrics::latest_for_sites`, for EXPLAIN.
const LATERAL_LATEST_SQL: &str = "SELECT s.id, m.at, m.cpu_seconds, m.memory_bytes, m.disk_bytes \
     FROM unnest($1::text[]) AS s(id) CROSS JOIN LATERAL ( \
       SELECT at, cpu_seconds, memory_bytes, disk_bytes FROM site_metrics \
       WHERE site_id = s.id ORDER BY at DESC LIMIT 1) m";

/// 30 days of per-minute samples for several sites (production shape):
/// the result matches the old `DISTINCT ON` query, the plan reads the
/// primary key backwards per site (no scan of the history), and the call
/// finishes well inside a generous bound.
#[tokio::test]
async fn latest_for_sites_with_a_month_of_samples_uses_the_index() {
    let (test, db) = test_db().await;
    let server = online_server(&db, 100_000, false).await;
    let plan = catalogue(&db, 512).await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let site = db
            .sites()
            .create(&new_site(
                Some(&server.id),
                &plan,
                &format!("m{i}.example.com"),
            ))
            .await
            .expect("site");
        ids.push(site.id);
    }
    // A sixth site with no samples at all.
    let empty = db
        .sites()
        .create(&new_site(Some(&server.id), &plan, "empty.example.com"))
        .await
        .expect("site");

    // Whole minutes ago, 30 days of history; each site's newest sample
    // is a different age so the answers differ per site.
    sqlx::query(
        "INSERT INTO site_metrics (site_id, at, cpu_seconds, memory_bytes, disk_bytes)
         SELECT s.id, date_trunc('minute', now()) - (g.n + s.ord) * interval '1 minute',
                g.n::float8, 1000 + g.n + s.ord, 5000 + g.n
         FROM unnest($1::text[]) WITH ORDINALITY AS s(id, ord)
         CROSS JOIN generate_series(0, 43199) AS g(n)",
    )
    .bind(&ids)
    .execute(&test.pool)
    .await
    .expect("seed");
    sqlx::query("ANALYZE site_metrics")
        .execute(&test.pool)
        .await
        .expect("analyze");

    let mut asked = ids.clone();
    asked.push(empty.id.clone());
    asked.push("no-such-site".to_string());

    let got = db.metrics().latest_for_sites(&asked).await.unwrap();

    let old: Vec<(String, chrono::DateTime<chrono::Utc>, f64, i64, i64)> =
        sqlx::query_as(OLD_LATEST_SQL)
            .bind(&asked)
            .fetch_all(&test.pool)
            .await
            .unwrap();
    assert_eq!(old.len(), 5);
    assert_eq!(got.len(), old.len(), "same sites, none for the empty ones");
    for (site_id, at, cpu, mem, disk) in old {
        let m = &got[&site_id];
        assert_eq!(
            (m.at, m.cpu_seconds, m.memory_bytes, m.disk_bytes),
            (at, cpu, mem, disk)
        );
    }
    assert!(!got.contains_key(&empty.id));

    // The plan: an index scan per site, never a scan of the table.
    let plan_rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS) {LATERAL_LATEST_SQL}"
    )))
    .bind(&asked)
    .fetch_all(&test.pool)
    .await
    .unwrap();
    let plan_text = plan_rows
        .into_iter()
        .map(|r| r.0)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan_text.contains("Index Scan Backward using site_metrics_pkey")
            || plan_text.contains("Index Only Scan Backward using site_metrics_pkey"),
        "expected a backward primary-key scan:\n{plan_text}"
    );
    assert!(
        !plan_text.contains("Seq Scan on site_metrics"),
        "{plan_text}"
    );
    assert!(!plan_text.contains("Sort"), "{plan_text}");
}

/// A statement_timeout cancellation yields `None` (the list then shows
/// sites without metrics) and the connection goes back to the pool usable.
#[tokio::test]
async fn latest_for_sites_within_is_cancelled_by_postgres_and_frees_the_connection() {
    let (test, db) = test_db().await;
    let s = site(&db).await;
    let now = chrono::Utc::now();
    db.metrics()
        .insert_batch(
            &s.server_id,
            &[setu_proto::SiteMetric {
                short_id: s.short_id.clone(),
                at: now,
                cpu_seconds: 1.0,
                memory_bytes: 1 << 20,
                disk_bytes: 1 << 20,
            }],
        )
        .await
        .unwrap();

    // Another session holds an exclusive lock, so the read must wait.
    let mut locker = test.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE site_metrics IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .unwrap();
    let ids = [s.id.clone()];
    let cancelled = db
        .metrics()
        .latest_for_sites_within(&ids, Some(Duration::from_millis(200)))
        .await
        .unwrap();
    assert!(cancelled.is_none(), "Postgres cancelled the blocked query");
    locker.rollback().await.unwrap();

    let ok = db
        .metrics()
        .latest_for_sites_within(&ids, Some(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("answers once the lock is gone");
    assert_eq!(ok[&s.id].memory_bytes, 1 << 20);
    // The timeout was transaction-local: it did not stick to the pooled connection.
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&test.pool)
        .await
        .unwrap();
    assert_eq!(timeout, "0");
}

/// Review Focus 3: NULL site ids never collide in the partial unique
/// index; a site's own active-job guard still holds.
#[tokio::test]
async fn jobs_without_a_site_never_collide_in_the_active_index() {
    let (_test, db) = test_db().await;
    let s = site(&db).await;
    for _ in 0..3 {
        db.jobs()
            .enqueue("delete_backup", None, Some(&s.server_id), None)
            .await
            .expect("site-less jobs coexist");
    }
    db.jobs()
        .enqueue("backup_site", Some(&s.id), Some(&s.server_id), None)
        .await
        .expect("first");
    let err = db
        .jobs()
        .enqueue("backup_site", Some(&s.id), Some(&s.server_id), None)
        .await
        .expect_err("second active job for the site");
    assert_eq!(err.code, ErrorCode::Conflict);
    let job = db
        .jobs()
        .active_for_site(&s.id)
        .await
        .unwrap()
        .expect("active");
    db.sites().delete(&s.id).await.expect("delete site");
    let kept = db
        .jobs()
        .get(&job.id)
        .await
        .expect("job row survives its site");
    assert_eq!(kept.site_id, None);
}

/// Review Focus 2: the old token works until the agent joins with the
/// rotated join token; then only the new one does.
#[tokio::test]
async fn rotate_keeps_the_old_token_until_the_rejoin() {
    let (_test, db) = test_db().await;
    let (pending, first_join) = db.servers().create_pending("web", false).await.unwrap();
    let (_, old) = db
        .servers()
        .join(&first_join, &join_input("n1", 4096), &sealer())
        .await
        .unwrap();

    let (rotating, join2) = db
        .servers()
        .rotate_join_token(&pending.id)
        .await
        .expect("rotate");
    assert!(join2.starts_with("setu_join_"));
    assert_eq!(
        rotating.status(chrono::Utc::now()),
        setu_db::ServerStatus::Rejoining
    );
    assert!(
        db.servers().by_token(&old).await.unwrap().is_some(),
        "old token still valid"
    );
    assert!(
        matches!(
            db.servers()
                .join(&first_join, &join_input("n9", 4096), &sealer())
                .await,
            Err(JoinError::Unknown)
        ),
        "the original join token is gone"
    );

    // A second rotation before the join replaces the first.
    let (_, join3) = db
        .servers()
        .rotate_join_token(&pending.id)
        .await
        .expect("rotate again");
    assert!(matches!(
        db.servers()
            .join(&join2, &join_input("n2", 4096), &sealer())
            .await,
        Err(JoinError::Unknown)
    ));
    let (joined, new) = db
        .servers()
        .join(&join3, &join_input("n3", 4096), &sealer())
        .await
        .expect("rejoin");
    assert_eq!(joined.id, pending.id, "same server row");
    assert_ne!(new, old);
    assert!(
        db.servers().by_token(&old).await.unwrap().is_none(),
        "old token invalid after the join"
    );
    assert_eq!(
        db.servers().by_token(&new).await.unwrap().map(|s| s.id),
        Some(pending.id.clone())
    );
    assert_eq!(
        joined.status(chrono::Utc::now()),
        setu_db::ServerStatus::Online
    );
}

#[tokio::test]
async fn rotated_join_retry_with_same_nonce_returns_same_token() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let (_, join2) = db.servers().rotate_join_token(&server.id).await.unwrap();
    let (_, t1) = db
        .servers()
        .join(&join2, &join_input("re-1", 4096), &sealer())
        .await
        .unwrap();
    let (_, t2) = db
        .servers()
        .join(&join2, &join_input("re-1", 4096), &sealer())
        .await
        .expect("lost response retried");
    assert_eq!(t1, t2);
    assert!(matches!(
        db.servers()
            .join(&join2, &join_input("other", 4096), &sealer())
            .await,
        Err(JoinError::NonceMismatch)
    ));
}

#[tokio::test]
async fn rotate_refuses_unjoined_and_unknown_servers() {
    let (_test, db) = test_db().await;
    let (pending, _) = db.servers().create_pending("never", false).await.unwrap();
    assert_eq!(
        db.servers()
            .rotate_join_token(&pending.id)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        db.servers()
            .rotate_join_token("nope")
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

/// A rotated server whose agent stopped heartbeating is `offline`, not
/// `rejoining`: the rejoin state only ever stands in for `online`.
#[tokio::test]
async fn rejoining_server_that_stopped_heartbeating_is_offline() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 4096, false).await;
    let (rotating, _) = db
        .servers()
        .rotate_join_token(&server.id)
        .await
        .expect("rotate");
    let now = chrono::Utc::now();
    assert_eq!(
        rotating.status(now),
        setu_db::ServerStatus::Rejoining,
        "fresh heartbeat while the rotated token is outstanding"
    );
    assert_eq!(
        rotating.status(now + chrono::Duration::seconds(120)),
        setu_db::ServerStatus::Offline,
        "stale heartbeat wins over the rejoin state"
    );
}

fn alias(host: &str, mode: &str) -> setu_db::SiteAlias {
    setu_db::SiteAlias {
        host: host.to_string(),
        mode: mode.to_string(),
    }
}

#[tokio::test]
async fn aliases_are_unique_per_host_and_replaced_as_a_set() {
    let (_test, db) = test_db().await;
    let a = site(&db).await;
    let b = db
        .sites()
        .create(&new_site(Some(&a.server_id), &a.plan_id, "b.example.com"))
        .await
        .expect("create b");
    db.aliases()
        .replace_with_route_job(
            &a.id,
            &a.server_id,
            &[
                alias("shop.example.com", "serve"),
                alias("old.example.com", "redirect"),
            ],
        )
        .await
        .expect("set a");
    let listed = db.aliases().list(&a.id).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].host, "old.example.com");

    // another site cannot take a listed host, nor another site's domain
    let err = db
        .aliases()
        .replace_with_route_job(&b.id, &b.server_id, &[alias("shop.example.com", "serve")])
        .await
        .expect_err("alias clash");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    let left = db.aliases().list(&b.id).await.unwrap();
    assert_eq!(left, vec![]);
    let err = db
        .aliases()
        .replace_with_route_job(&b.id, &b.server_id, &[alias("a.example.com", "serve")])
        .await
        .expect_err("domain clash");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
}

#[tokio::test]
async fn aliases_clash_with_a_www_name_in_both_directions_and_cascade() {
    let (_test, db) = test_db().await;
    let a = site(&db).await; // www_redirect is on by default
    let b = db
        .sites()
        .create(&new_site(Some(&a.server_id), &a.plan_id, "b.example.com"))
        .await
        .expect("create b");
    // an alias that is a's automatic www name
    let err = db
        .aliases()
        .replace_with_route_job(&b.id, &b.server_id, &[alias("www.a.example.com", "serve")])
        .await
        .expect_err("www clash");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");

    // a new site whose www name is another site's alias is refused
    db.aliases()
        .replace_with_route_job(&b.id, &b.server_id, &[alias("www.c.example.com", "serve")])
        .await
        .expect("set b");
    let err = db
        .sites()
        .create(&new_site(Some(&a.server_id), &a.plan_id, "c.example.com"))
        .await
        .expect_err("create over a www alias");
    assert!(matches!(err, CreateError::DomainTaken), "{err:?}");

    // deleting the site removes its aliases
    db.sites().delete(&b.id).await.unwrap();
    let left = db.aliases().list(&b.id).await.unwrap();
    assert_eq!(left, vec![]);
}

#[tokio::test]
async fn a_dead_pool_reports_its_cause_and_a_healthy_one_clears_it() {
    let (_t, db) = test_db().await;
    db.probe().await.expect("healthy pool");
    assert_eq!(db.health(), setu_db::DbHealth::default());

    let broken = Db::new(db.pool().clone());
    broken.pool().close().await;
    let err = broken.probe().await.expect_err("closed pool");
    assert_ne!(err, "");
    let h = broken.health();
    assert_eq!(h.consecutive_failures, 1);
    assert_eq!(h.last_error.as_deref(), Some(err.as_str()));
    broken.probe().await.expect_err("still closed");
    assert_eq!(broken.health().consecutive_failures, 2);
}

#[tokio::test]
async fn the_watchdog_returns_when_the_pool_is_dead_but_postgres_answers() {
    let test_db = TestDb::new().await;
    let broken = Db::new(test_db.pool.clone());
    broken.pool().close().await;
    tokio::time::timeout(
        Duration::from_secs(20),
        broken.watch(&test_db.url, Duration::from_millis(10), 3),
    )
    .await
    .expect("wedged pool detected");
    assert!(broken.health().consecutive_failures >= 3);
}
#[tokio::test]
async fn readiness_probes_do_not_count_towards_the_watchdog() {
    let test_db = TestDb::new().await;
    let broken = Db::new(test_db.pool.clone());
    broken.pool().close().await;
    for _ in 0..10 {
        assert!(broken.probe().await.is_err());
    }
    // Ten failures are on record, but the watchdog has seen none: with a
    // limit of 3 and a 200 ms period it cannot return inside 450 ms.
    let early = tokio::time::timeout(
        Duration::from_millis(450),
        broken.watch(&test_db.url, Duration::from_millis(200), 3),
    )
    .await;
    assert!(early.is_err(), "the watchdog used the shared counter");
}

fn change(plan_id: &str, memory_mb: Option<i32>, cpu_percent: Option<i32>) -> LimitsChange {
    LimitsChange {
        plan_id: plan_id.to_string(),
        overrides: SiteLimits {
            memory_mb,
            cpu_percent,
        },
    }
}

#[tokio::test]
async fn limits_follow_the_plan_until_overridden() {
    let (_test, db) = test_db().await;
    let site = site(&db).await;
    let eff = db.limits().effective(&site.id).await.expect("effective");
    assert_eq!(
        (eff.memory_mb, eff.cpu_percent, eff.disk_mb),
        (512, 100, 1024)
    );
    assert_eq!(eff.overrides, SiteLimits::default());

    let job = db
        .limits()
        .change_with_job(&site.id, &change(&site.plan_id, Some(768), None), None)
        .await
        .expect("change");
    assert_eq!(job.kind, LIMITS_JOB);
    assert_eq!(job.site_id.as_deref(), Some(site.id.as_str()));
    assert_eq!(job.server_id.as_deref(), Some(site.server_id.as_str()));
    let eff = db.limits().effective(&site.id).await.expect("effective");
    assert_eq!((eff.memory_mb, eff.cpu_percent), (768, 100));
    assert_eq!(
        db.limits().overrides(&site.id).await.expect("overrides"),
        SiteLimits {
            memory_mb: Some(768),
            cpu_percent: None
        }
    );
}

#[tokio::test]
async fn limits_change_moves_plan_and_clears_overrides() {
    let (test, db) = test_db().await;
    let site = site(&db).await;
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &site.id,
    )
    .await;
    db.limits()
        .change_with_job(&site.id, &change(&site.plan_id, Some(600), Some(50)), None)
        .await
        .expect("override");
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &site.id,
    )
    .await;
    let bigger = catalogue(&db, 1024).await;
    db.limits()
        .change_with_job(&site.id, &change(&bigger, None, None), None)
        .await
        .expect("move plan");
    let eff = db.limits().effective(&site.id).await.expect("effective");
    assert_eq!((eff.memory_mb, eff.cpu_percent), (1024, 100));
    assert_eq!(eff.overrides, SiteLimits::default());
    let moved = db.sites().get(&site.id).await.expect("get");
    assert_eq!(moved.plan_id, bigger);
}

#[tokio::test]
async fn limits_change_refuses_unknown_plan_and_active_job() {
    let (test, db) = test_db().await;
    let site = site(&db).await;
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &site.id,
    )
    .await;
    let err = db
        .limits()
        .change_with_job(&site.id, &change("nope", None, None), None)
        .await
        .expect_err("unknown plan");
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
    db.limits()
        .change_with_job(&site.id, &change(&site.plan_id, Some(600), None), None)
        .await
        .expect("first");
    let err = db
        .limits()
        .change_with_job(&site.id, &change(&site.plan_id, Some(700), None), None)
        .await
        .expect_err("active job");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    // Nothing of the refused change was stored.
    let eff = db.limits().effective(&site.id).await.expect("effective");
    assert_eq!(eff.memory_mb, 600);
}

#[tokio::test]
async fn capacity_counts_overrides_not_plan_memory() {
    let (test, db) = test_db().await;
    // 85 % of 2000 = 1700.
    let server = online_server(&db, 2000, false).await;
    let plan = catalogue(&db, 256).await;
    let a = db
        .sites()
        .create(&new_site(Some(&server.id), &plan, "a.example.com"))
        .await
        .expect("a");
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &a.id,
    )
    .await;
    // a grows to 1100: 1100 + 256 overhead ≤ 1700 (its own 256 is not counted twice).
    db.limits()
        .change_with_job(&a.id, &change(&plan, Some(1100), None), None)
        .await
        .expect("a fits alone");
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &a.id,
    )
    .await;
    // b at 512: 1100 + 512 + 256 = 1868 > 1700, so create counts a's override.
    let big = catalogue(&db, 512).await;
    let err = db
        .sites()
        .create(&new_site(Some(&server.id), &big, "b.example.com"))
        .await
        .expect_err("override counted");
    assert!(matches!(err, CreateError::NoCapacity), "{err:?}");
    // b at 256 fits: 1100 + 256 + 256 = 1612.
    db.sites()
        .create(&new_site(Some(&server.id), &plan, "b.example.com"))
        .await
        .expect("b fits");
    // a cannot grow to 1300 now: 256 + 1300 + 256 = 1812 > 1700.
    let err = db
        .limits()
        .change_with_job(&a.id, &change(&plan, Some(1300), None), None)
        .await
        .expect_err("no room");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert!(err.message.contains("MB free"), "{err:?}");
    assert_eq!(
        db.limits().effective(&a.id).await.expect("eff").memory_mb,
        1100
    );
    // a's room: 1700 - b's 256 - a's overhead 256 = 1188 (its own 1100 left out).
    assert_eq!(db.limits().room_mb(&a.id).await.expect("room"), 1188);
    assert_eq!(
        db.limits().room_mb("nope").await.expect_err("unknown").code,
        ErrorCode::NotFound
    );
}

/// A plan raise that commits while a limits change moving a site onto the
/// plan is under way: the change waits for the plan's lock and checks
/// capacity against the raised value (Fable review of #40, P2).
#[tokio::test]
async fn limits_change_checks_a_plan_raise_that_holds_the_plan() {
    let (test, db) = test_db().await;
    // 85 % of 2000 = 1700; the site's overhead is 256.
    let server = online_server(&db, 2000, false).await;
    let small = catalogue(&db, 256).await;
    let target = catalogue(&db, 512).await;
    let s = db
        .sites()
        .create(&new_site(Some(&server.id), &small, "s.example.com"))
        .await
        .expect("s");
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &s.id,
    )
    .await;

    // The plan edit holds the plan, as `update_plan` does.
    let mut edit = test.pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM plans WHERE id = $1 FOR UPDATE")
        .bind(&target)
        .execute(&mut *edit)
        .await
        .expect("lock plan");

    let done = std::sync::atomic::AtomicBool::new(false);
    let move_site = async {
        let r = db
            .limits()
            .change_with_job(&s.id, &change(&target, None, None), None)
            .await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    };
    let raise = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "the change did not wait for the plan edit"
        );
        // 1600 + 256 = 1856 > 1700: fits only at the old 512.
        sqlx::query("UPDATE plans SET memory_mb = 1600 WHERE id = $1")
            .bind(&target)
            .execute(&mut *edit)
            .await
            .expect("raise");
        edit.commit().await.expect("commit");
    };
    let (moved, ()) = tokio::join!(move_site, raise);
    let err = moved.expect_err("checked against the raised plan");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert!(err.message.contains("1600 MB asked"), "{err:?}");
    // Nothing stored: the site stays on its plan with no queued job.
    assert_eq!(db.sites().get(&s.id).await.expect("get").plan_id, small);
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE site_id = $1 AND status IN ('queued', 'running')",
    )
    .bind(&s.id)
    .fetch_one(&test.pool)
    .await
    .expect("jobs");
    assert_eq!(active, 0);
}

/// A plan raise that commits while a site is being created on that plan:
/// the create waits for the plan's lock and admits the site against the
/// raised value (the create half of the Fable P2 on #40).
#[tokio::test]
async fn create_site_checks_a_plan_raise_that_holds_the_plan() {
    let (test, db) = test_db().await;
    // 85 % of 2000 = 1700; the server's overhead is 256.
    let server = online_server(&db, 2000, false).await;
    let plan = catalogue(&db, 512).await;

    // The plan edit holds the plan, as `update_plan` does.
    let mut edit = test.pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM plans WHERE id = $1 FOR UPDATE")
        .bind(&plan)
        .execute(&mut *edit)
        .await
        .expect("lock plan");

    let done = std::sync::atomic::AtomicBool::new(false);
    let create = async {
        let r = db
            .sites()
            .create(&new_site(Some(&server.id), &plan, "r.example.com"))
            .await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    };
    let raise = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "the create did not wait for the plan edit"
        );
        // 1600 + 256 = 1856 > 1700: fits only at the old 512.
        sqlx::query("UPDATE plans SET memory_mb = 1600 WHERE id = $1")
            .bind(&plan)
            .execute(&mut *edit)
            .await
            .expect("raise");
        edit.commit().await.expect("commit");
    };
    let (created, ()) = tokio::join!(create, raise);
    let err = created.expect_err("checked against the raised plan");
    assert!(matches!(err, CreateError::NoCapacity), "{err:?}");
    let sites: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sites WHERE server_id = $1")
        .bind(&server.id)
        .fetch_one(&test.pool)
        .await
        .expect("sites");
    assert_eq!(sites, 0);
}

#[tokio::test]
async fn create_site_refuses_an_unknown_plan() {
    let (_test, db) = test_db().await;
    let server = online_server(&db, 2000, false).await;
    catalogue(&db, 512).await;
    let err = db
        .sites()
        .create(&new_site(Some(&server.id), "no-such-plan", "u.example.com"))
        .await
        .expect_err("unknown plan");
    let CreateError::Db(e) = err else {
        panic!("not a db error: {err:?}");
    };
    assert_eq!(e.code, ErrorCode::NotFound, "{e:?}");
}

#[tokio::test]
async fn peak_memory_reads_samples_since() {
    let (test, db) = test_db().await;
    let site = site(&db).await;
    let since = chrono::Utc::now() - chrono::Duration::hours(24);
    assert_eq!(
        db.limits()
            .peak_memory_mb(&site.id, since)
            .await
            .expect("none"),
        None
    );
    for (age_h, bytes) in [
        (30_i64, 900_i64 << 20),
        (2, (300 << 20) + 1),
        (1, 200 << 20),
    ] {
        sqlx::query(
            "INSERT INTO site_metrics (site_id, at, cpu_seconds, memory_bytes, disk_bytes) \
             VALUES ($1, now() - make_interval(hours => $2::int), 0, $3, 0)",
        )
        .bind(&site.id)
        .bind(i32::try_from(age_h).expect("hours"))
        .bind(bytes)
        .execute(&test.pool)
        .await
        .expect("sample");
    }
    // The 30 h old 900 MB sample is out; 300 MB + 1 byte rounds up.
    assert_eq!(
        db.limits()
            .peak_memory_mb(&site.id, since)
            .await
            .expect("peak"),
        Some(301)
    );
}

fn plan_edit(memory_mb: i32, cpu_percent: i32) -> NewPlan {
    NewPlan {
        name: "edited".to_string(),
        memory_mb,
        cpu_percent,
        disk_mb: 1024,
        allowed_app_ids: None,
    }
}

/// Four running sites of a 512 MB plan on a 4000 MB server: b overrides
/// both values, c memory only, d is back to provisioning.
async fn following_sites(test: &TestDb, db: &Db) -> (String, Vec<String>) {
    // 85 % of 4000 = 3400.
    let server = online_server(db, 4000, false).await;
    let plan = catalogue(db, 512).await;
    let mut ids = Vec::new();
    for domain in [
        "a.example.com",
        "b.example.com",
        "c.example.com",
        "d.example.com",
    ] {
        let s = db
            .sites()
            .create(&new_site(Some(&server.id), &plan, domain))
            .await
            .expect("site");
        exec(
            test,
            "UPDATE jobs SET status = 'done' WHERE site_id = $1",
            &s.id,
        )
        .await;
        exec(
            test,
            "UPDATE sites SET status = 'running' WHERE id = $1",
            &s.id,
        )
        .await;
        ids.push(s.id);
    }
    for (id, mem, cpu) in [(&ids[1], Some(600), Some(50)), (&ids[2], Some(600), None)] {
        db.limits()
            .change_with_job(id, &change(&plan, mem, cpu), None)
            .await
            .expect("override");
        exec(
            test,
            "UPDATE jobs SET status = 'done' WHERE site_id = $1",
            id,
        )
        .await;
    }
    exec(
        test,
        "UPDATE sites SET status = 'provisioning' WHERE id = $1",
        &ids[3],
    )
    .await;
    (plan, ids)
}

#[tokio::test]
async fn update_plan_refuses_active_jobs_capacity_and_unknown_plans() {
    let (test, db) = test_db().await;
    let (plan, ids) = following_sites(&test, &db).await;
    // An active job on a following site refuses the edit; nothing changes.
    let site_a = db.sites().get(&ids[0]).await.expect("a");
    let active = db
        .jobs()
        .enqueue("backup_site", Some(&ids[0]), Some(&site_a.server_id), None)
        .await
        .expect("active job");
    let err = db
        .limits()
        .update_plan(&plan, &plan_edit(512, 80))
        .await
        .expect_err("active job");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert!(err.message.contains("a.example.com"), "{err:?}");
    assert_eq!(
        db.limits()
            .effective(&ids[0])
            .await
            .expect("eff")
            .cpu_percent,
        100
    );
    let jobs = db.jobs().list_recent(50).await.expect("jobs");
    assert_eq!(
        jobs.iter()
            .filter(|j| j.status == "queued" || j.status == "running")
            .map(|j| j.id.as_str())
            .collect::<Vec<_>>(),
        [active.id.as_str()],
        "the 409 queued nothing"
    );
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &ids[0],
    )
    .await;
    // Review of #40 (P2): a site in `provisioning` with an active job
    // (which already read the old plan) refuses the edit too, though it
    // would get no limits_update itself.
    let site_d = db.sites().get(&ids[3]).await.expect("d");
    db.jobs()
        .enqueue(
            "provision_site",
            Some(&ids[3]),
            Some(&site_d.server_id),
            None,
        )
        .await
        .expect("provision job");
    let err = db
        .limits()
        .update_plan(&plan, &plan_edit(512, 80))
        .await
        .expect_err("provisioning site's job");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert!(err.message.contains("d.example.com"), "{err:?}");
    assert_eq!(
        db.limits()
            .effective(&ids[3])
            .await
            .expect("eff")
            .cpu_percent,
        100
    );
    exec(
        &test,
        "UPDATE jobs SET status = 'done' WHERE site_id = $1",
        &ids[3],
    )
    .await;
    // A memory raise past capacity: a, d at 1500 and b, c at 600 = 4200 > 3400.
    let err = db
        .limits()
        .update_plan(&plan, &plan_edit(1500, 80))
        .await
        .expect_err("no room");
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert!(err.message.contains("insufficient capacity"), "{err:?}");
    assert_eq!(
        db.limits().effective(&ids[0]).await.expect("eff").memory_mb,
        512
    );
    assert_eq!(
        db.limits()
            .update_plan("nope", &plan_edit(1, 1))
            .await
            .expect_err("unknown")
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn update_plan_fans_out_to_following_sites() {
    let (test, db) = test_db().await;
    let (plan, ids) = following_sites(&test, &db).await;
    let up = db
        .limits()
        .update_plan(&plan, &plan_edit(768, 80))
        .await
        .expect("edit");
    assert_eq!((up.plan.memory_mb, up.plan.cpu_percent), (768, 80));
    // a follows both, c the CPU; b overrides both, d is provisioning.
    let mut queued: Vec<_> = up.jobs.iter().filter_map(|j| j.site_id.clone()).collect();
    queued.sort();
    let mut expected = vec![ids[0].clone(), ids[2].clone()];
    expected.sort();
    assert_eq!(queued, expected);
    assert!(up.jobs.iter().all(|j| j.kind == LIMITS_JOB));
    let c = db.limits().effective(&ids[2]).await.expect("eff");
    assert_eq!((c.memory_mb, c.cpu_percent), (600, 80));
    // A name-only edit queues nothing.
    for id in &ids {
        exec(
            &test,
            "UPDATE jobs SET status = 'done' WHERE site_id = $1",
            id,
        )
        .await;
    }
    let up = db
        .limits()
        .update_plan(&plan, &plan_edit(768, 80))
        .await
        .expect("same limits");
    assert!(up.jobs.is_empty());
}

fn kill(short: &str, at: chrono::DateTime<chrono::Utc>, peak: Option<u64>) -> setu_proto::OomKill {
    setu_proto::OomKill {
        short_id: short.to_string(),
        at,
        memory_peak_bytes: peak,
    }
}

#[tokio::test]
async fn oom_kills_are_stored_once_per_site() {
    let (test, db) = test_db().await;
    let s = site(&db).await;
    let other_server = online_server(&db, 100_000, false).await;
    let now = chrono::Utc::now();
    let t1 = now - chrono::Duration::minutes(10);
    let t2 = now - chrono::Duration::minutes(5);
    let repo = db.oom_kills();

    // Another server cannot report this site; unknown short ids drop.
    let n = repo
        .record(&other_server.id, &[kill(&s.short_id, t1, Some(1))], now)
        .await
        .expect("record other");
    assert_eq!(n, 0);
    assert!(repo.summary(&s.id, now).await.expect("summary").is_none());

    // A kill without its peak gains it when reported again; reported
    // twice it stays one row.
    let n = repo
        .record(
            &s.server_id,
            &[kill(&s.short_id, t1, None), kill("zzzz9999", t1, None)],
            now,
        )
        .await
        .expect("record");
    assert_eq!(n, 1);
    let n = repo
        .record(
            &s.server_id,
            &[
                kill(&s.short_id, t1, Some(536_870_912)),
                kill(&s.short_id, t2, None),
            ],
            now,
        )
        .await
        .expect("record again");
    assert_eq!(n, 1, "only t2 is new");
    repo.record(&s.server_id, &[kill(&s.short_id, t1, Some(7))], now)
        .await
        .expect("record peak again");
    let sum = repo
        .summary(&s.id, now)
        .await
        .expect("summary")
        .expect("some");
    assert_eq!(sum.count_24h, 2);
    assert_eq!(sum.at.timestamp_micros(), t2.timestamp_micros());
    assert_eq!(sum.memory_peak_bytes, None);
    let first: Option<i64> = sqlx::query_scalar(
        "SELECT memory_peak_bytes FROM site_oom_kills WHERE site_id = $1 AND at = $2",
    )
    .bind(&s.id)
    .bind(t1)
    .fetch_one(&test.pool)
    .await
    .expect("peak");
    assert_eq!(first, Some(536_870_912), "a stored peak is never replaced");
    // Outside the 24 h window there is no summary.
    let later = now + chrono::Duration::hours(25);
    assert!(repo.summary(&s.id, later).await.expect("summary").is_none());
}

#[tokio::test]
async fn oom_record_bounds_the_list() {
    let (test, db) = test_db().await;
    let s = site(&db).await;
    let now = chrono::Utc::now();
    let t1 = now - chrono::Duration::minutes(10);
    let repo = db.oom_kills();
    // The same kill twice in one list is one row with the peak either
    // copy had (Postgres refuses to upsert one row twice in a statement).
    let n = repo
        .record(
            &s.server_id,
            &[kill(&s.short_id, t1, None), kill(&s.short_id, t1, Some(9))],
            now,
        )
        .await
        .expect("duplicate pair");
    assert_eq!(n, 1);
    let sum = repo
        .summary(&s.id, now)
        .await
        .expect("summary")
        .expect("some");
    assert_eq!((sum.count_24h, sum.memory_peak_bytes), (1, Some(9)));
    // Two times 100 ns apart in the same microsecond: Postgres stores
    // microseconds, so they are one row, not a failed upsert.
    let micro = chrono::DateTime::from_timestamp_micros(
        (now - chrono::Duration::minutes(20)).timestamp_micros(),
    )
    .expect("micros");
    let n = repo
        .record(
            &s.server_id,
            &[
                kill(
                    &s.short_id,
                    micro + chrono::Duration::nanoseconds(100),
                    None,
                ),
                kill(
                    &s.short_id,
                    micro + chrono::Duration::nanoseconds(200),
                    Some(7),
                ),
            ],
            now,
        )
        .await
        .expect("sub-microsecond pair");
    assert_eq!(n, 1);
    let stored: Vec<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT at FROM site_oom_kills WHERE site_id = $1 AND at < $2")
            .bind(&s.id)
            .bind(t1)
            .fetch_all(&test.pool)
            .await
            .expect("stored");
    assert_eq!(stored, vec![micro]);
    // Ahead of the clock or older than the agent's lookback: dropped.
    let n = repo
        .record(
            &s.server_id,
            &[
                kill(&s.short_id, now + chrono::Duration::hours(1), None),
                kill(&s.short_id, now - chrono::Duration::hours(30), None),
            ],
            now,
        )
        .await
        .expect("out of window");
    assert_eq!(n, 0);
    // Over the cap: the newest are kept.
    let max = setu_proto::MAX_OOM_KILLS_PER_HEARTBEAT;
    let many: Vec<_> = (0..max + 5)
        .map(|i| {
            let secs = i64::try_from(i).expect("small");
            kill(&s.short_id, t1 + chrono::Duration::seconds(secs + 1), None)
        })
        .collect();
    let n = repo.record(&s.server_id, &many, now).await.expect("many");
    assert_eq!(n, max as u64);
    let oldest_kept: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT min(at) FROM site_oom_kills WHERE site_id = $1 AND at > $2")
            .bind(&s.id)
            .bind(t1)
            .fetch_one(&test.pool)
            .await
            .expect("min");
    assert_eq!(
        oldest_kept.map(|t| t.timestamp_micros()),
        Some((t1 + chrono::Duration::seconds(6)).timestamp_micros())
    );
}

#[tokio::test]
async fn oom_alert_limit_follows_the_site_override() {
    let (test, db) = test_db().await;
    let s = site(&db).await;
    let now = chrono::Utc::now();
    let repo = db.oom_kills();
    repo.record(
        &s.server_id,
        &[kill(&s.short_id, now - chrono::Duration::minutes(1), None)],
        now - chrono::Duration::minutes(1),
    )
    .await
    .expect("record");
    sqlx::query("INSERT INTO site_limits (site_id, memory_mb) VALUES ($1, 1024)")
        .bind(&s.id)
        .execute(&test.pool)
        .await
        .expect("override");
    let pending = repo
        .pending_alerts(
            now,
            Duration::from_secs(30),
            Duration::from_hours(24),
            Duration::from_hours(1),
        )
        .await
        .expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].memory_limit_mb, 1024,
        "the override, not the plan's 512"
    );
}

#[tokio::test]
async fn oom_alerts_settle_cool_down_and_age_out() {
    let (test, db) = test_db().await;
    let s = site(&db).await;
    let now = chrono::Utc::now();
    let t1 = now - chrono::Duration::minutes(10);
    let t2 = now - chrono::Duration::minutes(5);
    let repo = db.oom_kills();
    repo.record(
        &s.server_id,
        &[kill(&s.short_id, t1, Some(1)), kill(&s.short_id, t2, None)],
        now,
    )
    .await
    .expect("record");
    let settle = Duration::from_secs(30);
    let max_age = Duration::from_hours(24);
    let cool = Duration::from_hours(1);
    // Rows stored just now have not settled yet.
    assert_eq!(
        repo.pending_alerts(now, settle, max_age, cool)
            .await
            .expect("pending"),
        vec![]
    );
    let soon = chrono::Utc::now() + chrono::Duration::minutes(1);
    let pending = repo
        .pending_alerts(soon, settle, max_age, cool)
        .await
        .expect("pending");
    assert_eq!(pending.len(), 1);
    let p = &pending[0];
    assert_eq!((p.site_id.as_str(), p.kills), (s.id.as_str(), 2));
    assert_eq!(p.at.timestamp_micros(), t2.timestamp_micros());
    assert_eq!(p.domain, "a.example.com");
    assert_eq!(p.memory_limit_mb, 512);
    assert_eq!(
        repo.mark_notified(&s.id, p.stored_through, soon)
            .await
            .expect("mark"),
        2
    );

    // A new kill inside the cool-down waits; after it, it goes out alone.
    let t3 = now - chrono::Duration::minutes(1);
    repo.record(&s.server_id, &[kill(&s.short_id, t3, Some(3))], now)
        .await
        .expect("record t3");
    let in_cool = soon + chrono::Duration::minutes(10);
    assert_eq!(
        repo.pending_alerts(in_cool, settle, max_age, cool)
            .await
            .expect("pending"),
        vec![]
    );
    let after = soon + chrono::Duration::minutes(61);
    let pending = repo
        .pending_alerts(after, settle, max_age, cool)
        .await
        .expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(
        (pending[0].kills, pending[0].memory_peak_bytes),
        (1, Some(3))
    );
    // Older than max_age: never sent.
    let stale = chrono::Utc::now() + chrono::Duration::hours(25);
    assert_eq!(
        repo.pending_alerts(stale, settle, max_age, cool)
            .await
            .expect("pending"),
        vec![]
    );

    // A kill stored after the alert query, with an older journal time (a
    // late report), is not marked by that query's alert.
    let t0 = now - chrono::Duration::minutes(30);
    let late = after + chrono::Duration::minutes(5);
    repo.record(&s.server_id, &[kill(&s.short_id, t0, None)], late)
        .await
        .expect("record late");
    assert_eq!(
        repo.mark_notified(&s.id, pending[0].stored_through, after)
            .await
            .expect("mark"),
        1,
        "only t3"
    );
    exec(
        &test,
        "DELETE FROM site_oom_kills WHERE site_id = $1 AND notified_at IS NULL",
        &s.id,
    )
    .await;

    // Pruning keeps recent kills and removes old ones.
    assert_eq!(
        repo.prune(Duration::from_secs(120)).await.expect("prune"),
        2
    );
    assert_eq!(repo.prune(Duration::from_secs(1)).await.expect("prune"), 1);
}
