// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `GET/PUT /sites/{id}/limits` and the plan edit fan-out (site limits,
//! 2026-12-01). Each test boots [`TestServer`] with a [`FakeAgent`]; the
//! real `Runner` provisions and applies, and tests poll the job.

use std::time::Duration;

use serde_json::{json, Value};
use setu_api::testing::TestServer;
use setu_jobs::testing::FakeAgent;
use setu_testkit::TestDb;

const SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn hello_toml() -> String {
    format!(
        r#"schema = 1

[app]
id = "hello"
name = "Hello"
version = "0.1.0"
homepage = "https://example.com"
health = "/healthz"
admin_path = "/"

[run]
kind = "binary"
args = ["serve"]

[run.binary]
"x86_64-linux" = {{ url = "https://example.com/hello-0.1.0.tar.gz", sha256 = "{SHA256}", exec = "hello" }}

[needs]
dirs = []

[env]
HELLO_LABEL = {{ value = "hello-world" }}

[limits.default]
memory_mb = 256
cpu_percent = 50
disk_mb = 1024

[backup]
postgres = true
dirs = []

[update]
strategy = "replace"
"#
    )
}

fn unique(prefix: &str) -> String {
    // A ULID's first characters are its timestamp: take the random tail,
    // so two names made in the same few hundred ms differ.
    let id = setu_common::new_id();
    format!("{prefix}-{}", id[id.len() - 8..].to_lowercase())
}

/// A joined server with `memory_mb` and 2 cores, its agent at `agent`.
async fn online_server(srv: &TestServer, memory_mb: i64, agent: &'static str) -> String {
    let name = unique("srv");
    let (_pending, join_token) = srv
        .db
        .servers()
        .create_pending(&name, false)
        .await
        .expect("create pending");
    let input = setu_db::JoinInput {
        nonce: String::new(),
        hostname: name.clone(),
        public_ip: None,
        arch: "x86_64".to_string(),
        os: "linux".to_string(),
        cpu_cores: 2,
        memory_mb,
        disk_mb: 102_400,
    };
    let key = setu_common::SecretKey::from_hex(&"ab".repeat(32)).expect("key");
    let (server, _token) = srv
        .db
        .servers()
        .join(&join_token, &input, &setu_common::Sealer::new(&key))
        .await
        .expect("join");
    srv.db
        .servers()
        .heartbeat(
            &server.id,
            &setu_db::HeartbeatInput {
                agent_version: agent,
                boot_id: None,
                load1: 0.0,
                mem_free_mb: 0,
                disk_free_mb: 0,
                metrics: &[],
            },
        )
        .await
        .expect("heartbeat");
    server.id
}

async fn poll_job(srv: &TestServer, client: &reqwest::Client, job_id: &str) -> Value {
    for _ in 0..40 {
        let resp = client
            .get(srv.url(&format!("/api/v1/jobs/{job_id}")))
            .send()
            .await
            .expect("poll job sends");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.expect("job body is json");
        match body["status"].as_str().unwrap_or("") {
            "done" | "failed" => return body,
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    panic!("job {job_id} did not finish in 20 s");
}

/// A plan through the API; returns its id.
async fn plan(owner: &reqwest::Client, srv: &TestServer, memory_mb: u32, apps: Value) -> String {
    let resp = owner
        .post(srv.url("/api/v1/plans"))
        .json(&json!({
            "name": unique("plan"),
            "limits": {"memory_mb": memory_mb, "cpu_percent": 100, "disk_mb": 1024},
            "allowed_app_ids": apps,
        }))
        .send()
        .await
        .expect("plan sends");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    resp.json::<Value>().await.expect("json")["id"]
        .as_str()
        .expect("id")
        .to_string()
}

/// The app, a server and a provisioned (running) site on plan `plan_id`.
async fn running_site(
    srv: &TestServer,
    owner: &reqwest::Client,
    server_id: &str,
    plan_id: &str,
) -> String {
    let resp = owner
        .post(srv.url("/api/v1/sites"))
        .json(&json!({
            "name": unique("site"),
            "app_id": "hello",
            "version": "0.1.0",
            "plan_id": plan_id,
            "server_id": server_id,
            "domain": format!("{}.example.com", unique("lim")),
            "owner_email": "owner@example.com",
        }))
        .send()
        .await
        .expect("post site");
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let out: Value = resp.json().await.expect("json");
    let done = poll_job(srv, owner, out["job"]["id"].as_str().expect("job")).await;
    assert_eq!(done["status"], json!("done"), "provision: {done}");
    out["site"]["id"].as_str().expect("site id").to_string()
}

async fn publish(srv: &TestServer, owner: &reqwest::Client) {
    let resp = owner
        .post(srv.url("/api/v1/apps"))
        .json(&json!({"toml": hello_toml()}))
        .send()
        .await
        .expect("app sends");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

async fn put_limits(
    srv: &TestServer,
    client: &reqwest::Client,
    site_id: &str,
    body: Value,
) -> reqwest::Response {
    client
        .put(srv.url(&format!("/api/v1/sites/{site_id}/limits")))
        .json(&body)
        .send()
        .await
        .expect("put limits")
}

fn limits_of(cmd: &Value, path: &str) -> (u64, u64) {
    let l = cmd.pointer(path).expect("limits");
    (
        l["memory_mb"].as_u64().expect("memory"),
        l["cpu_percent"].as_u64().expect("cpu"),
    )
}

#[tokio::test]
async fn put_limits_applies_overrides_without_a_restart() {
    let srv = TestServer::spawn(TestDb::new().await, FakeAgent::new()).await;
    let owner = srv.login_as_owner().await;
    let viewer = srv.login_as("viewer").await;
    publish(&srv, &owner).await;
    let server = online_server(&srv, 4096, "0.1.8").await;
    let p512 = plan(&owner, &srv, 512, Value::Null).await;
    let site = running_site(&srv, &owner, &server, &p512).await;

    let got: Value = owner
        .get(srv.url(&format!("/api/v1/sites/{site}/limits")))
        .send()
        .await
        .expect("get")
        .json()
        .await
        .expect("json");
    assert_eq!(got["memory_mb"], json!(512));
    assert_eq!(got["memory_override"], Value::Null);
    assert_eq!(got["max_cpu_percent"], json!(200));
    // 85 % of 4096 = 3481, less the site overhead 256; its own 512 is free.
    assert_eq!(got["room_mb"], json!(3225));
    assert_eq!(got["peak_memory_mb_24h"], Value::Null);

    let denied = put_limits(&srv, &viewer, &site, json!({"plan_id": p512})).await;
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    let restarts = srv.agent.call_count("restart");
    let ok = put_limits(
        &srv,
        &owner,
        &site,
        json!({"plan_id": p512, "memory_mb": 900, "cpu_percent": 150}),
    )
    .await;
    assert_eq!(ok.status(), reqwest::StatusCode::ACCEPTED);
    let body: Value = ok.json().await.expect("json");
    assert_eq!(body["limits"]["memory_mb"], json!(900));
    assert_eq!(body["limits"]["cpu_override"], json!(150));
    assert_eq!(body["job"]["kind"], json!("limits_update"));
    let job_id = body["job"]["id"].as_str().expect("job id");
    let row = srv.db.jobs().get(job_id).await.expect("job row");
    assert_eq!(row.payload["from"]["memory_mb"], json!(512));
    assert_eq!(row.payload["to"]["memory_mb"], json!(900));
    let done = poll_job(&srv, &owner, job_id).await;
    assert_eq!(done["status"], json!("done"), "limits_update: {done}");
    let apply = srv.agent.commands_of("apply_limits");
    assert_eq!(
        limits_of(apply.last().expect("apply"), "/limits"),
        (900, 150)
    );
    let unit = srv.agent.commands_of("write_unit");
    assert_eq!(
        limits_of(unit.last().expect("unit"), "/site/limits"),
        (900, 150)
    );
    assert_eq!(srv.agent.call_count("restart"), restarts, "no restart");
    let audits = srv.db.audit().list_recent(50).await.expect("audit");
    assert!(audits
        .iter()
        .any(|a| a.action == "site.limits_update" && a.target_id.as_deref() == Some(&site)));

    let detail: Value = owner
        .get(srv.url(&format!("/api/v1/sites/{site}")))
        .send()
        .await
        .expect("get site")
        .json()
        .await
        .expect("json");
    assert_eq!(detail["limits"]["memory_mb"], json!(900));
    assert_eq!(detail["limits"]["cpu_percent"], json!(150));
    assert_eq!(detail["limits"]["plan_id"], json!(p512));

    // Null overrides follow the plan again.
    let back = put_limits(&srv, &owner, &site, json!({"plan_id": p512})).await;
    assert_eq!(back.status(), reqwest::StatusCode::ACCEPTED);
    let body: Value = back.json().await.expect("json");
    assert_eq!(body["limits"]["memory_mb"], json!(512));
    assert_eq!(body["limits"]["memory_override"], Value::Null);
    poll_job(&srv, &owner, body["job"]["id"].as_str().expect("id")).await;
}

#[tokio::test]
async fn put_limits_refusals() {
    let srv = TestServer::spawn(TestDb::new().await, FakeAgent::new()).await;
    let owner = srv.login_as_owner().await;
    publish(&srv, &owner).await;
    let server = online_server(&srv, 2048, "0.1.8").await;
    let p512 = plan(&owner, &srv, 512, Value::Null).await;
    let other_app = plan(&owner, &srv, 512, json!(["not-hello"])).await;
    let site = running_site(&srv, &owner, &server, &p512).await;
    let status = |r: reqwest::Response| r.status();

    for (body, want, why) in [
        (json!({"plan_id": "nope"}), 404, "unknown plan"),
        (
            json!({"plan_id": other_app}),
            400,
            "plan does not allow the app",
        ),
        (
            json!({"plan_id": p512, "memory_mb": 32}),
            400,
            "memory below 64",
        ),
        (
            json!({"plan_id": p512, "memory_mb": 4096}),
            400,
            "memory above the server's",
        ),
        (json!({"plan_id": p512, "cpu_percent": 0}), 400, "cpu 0"),
        (
            json!({"plan_id": p512, "cpu_percent": 201}),
            400,
            "cpu above 100 per core",
        ),
        // 85 % of 2048 = 1740; 1600 + 256 overhead does not fit.
        (json!({"plan_id": p512, "memory_mb": 1600}), 409, "capacity"),
    ] {
        let got = status(put_limits(&srv, &owner, &site, body).await);
        assert_eq!(got.as_u16(), want, "{why}");
    }
    let eff = srv.db.limits().effective(&site).await.expect("eff");
    assert_eq!(eff.memory_mb, 512, "nothing stored");

    // An active job on the site: 409.
    let first = put_limits(
        &srv,
        &owner,
        &site,
        json!({"plan_id": p512, "memory_mb": 600}),
    )
    .await;
    assert_eq!(first.status(), reqwest::StatusCode::ACCEPTED);
    srv.agent.delay("write_unit", Duration::from_secs(3));
    let second = put_limits(
        &srv,
        &owner,
        &site,
        json!({"plan_id": p512, "memory_mb": 700}),
    )
    .await;
    // Either the first job still runs (409) or it finished in between (202).
    assert!(
        matches!(second.status().as_u16(), 409 | 202),
        "{}",
        second.status()
    );

    // A failed site: 409.
    sqlx::query("UPDATE jobs SET status = 'done' WHERE site_id = $1")
        .bind(&site)
        .execute(srv.db.pool())
        .await
        .expect("finish jobs");
    sqlx::query("UPDATE sites SET status = 'failed' WHERE id = $1")
        .bind(&site)
        .execute(srv.db.pool())
        .await
        .expect("fail site");
    let failed = put_limits(&srv, &owner, &site, json!({"plan_id": p512})).await;
    assert_eq!(failed.status(), reqwest::StatusCode::CONFLICT);
}

#[tokio::test]
async fn plan_edit_queues_limits_for_following_sites() {
    let srv = TestServer::spawn(TestDb::new().await, FakeAgent::new()).await;
    let owner = srv.login_as_owner().await;
    publish(&srv, &owner).await;
    let server = online_server(&srv, 4096, "0.1.7").await;
    let p = plan(&owner, &srv, 512, Value::Null).await;
    let a = running_site(&srv, &owner, &server, &p).await;
    let b = running_site(&srv, &owner, &server, &p).await;
    // b overrides both values: left alone.
    let r = put_limits(
        &srv,
        &owner,
        &b,
        json!({"plan_id": p, "memory_mb": 300, "cpu_percent": 50}),
    )
    .await;
    let job: Value = r.json().await.expect("json");
    poll_job(&srv, &owner, job["job"]["id"].as_str().expect("id")).await;

    let edit = |memory_mb: u32| {
        owner
            .put(srv.url(&format!("/api/v1/plans/{p}")))
            .json(&json!({
                "name": "edited",
                "limits": {"memory_mb": memory_mb, "cpu_percent": 100, "disk_mb": 1024},
            }))
            .send()
    };
    // Renaming only: no jobs.
    let same: Value = edit(512).await.expect("edit").json().await.expect("json");
    assert_eq!(same["sites_updated"], json!(0));

    // 85 % of 4096 = 3481: a at 3000 + b's 300 + 256 overhead does not fit.
    let refused = edit(3000).await.expect("edit");
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let msg: Value = refused.json().await.expect("json");
    assert!(msg.to_string().contains("insufficient capacity"), "{msg}");
    let stored = srv.db.plans().get(&p).await.expect("plan");
    assert_eq!(stored.memory_mb, 512, "nothing stored");

    let restarts = srv.agent.call_count("restart");
    let ok = edit(768).await.expect("edit");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let body: Value = ok.json().await.expect("json");
    assert_eq!(body["sites_updated"], json!(1));
    assert_eq!(body["limits"]["memory_mb"], json!(768));
    let jobs = srv.db.jobs().list_recent(50).await.expect("jobs");
    let job = jobs
        .iter()
        .find(|j| j.kind == "limits_update" && j.site_id.as_deref() == Some(a.as_str()))
        .expect("a's job");
    let done = poll_job(&srv, &owner, &job.id).await;
    assert_eq!(done["status"], json!("done"), "{done}");
    // An agent older than 0.1.8 gets a restart in place of apply_limits.
    assert_eq!(srv.agent.call_count("restart"), restarts + 1);
    let unit = srv.agent.commands_of("write_unit");
    assert_eq!(
        limits_of(unit.last().expect("unit"), "/site/limits"),
        (768, 100)
    );
    assert_eq!(
        srv.db.limits().effective(&b).await.expect("b").memory_mb,
        300
    );
}
