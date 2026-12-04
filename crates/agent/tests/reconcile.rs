// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `reconcile::run`: Caddy rebuilt from `state.json` and `agent.toml`.

use setu_agent::caddy::{CaddyAdmin, PanelRoute, ROUTES_PATH};
use setu_agent::state::SiteRecord;
use setu_agent::{AgentConfig, FakeCaddy, FakeHelper, FakePostgres, Paths, PostgresAdmin, State};

fn record(domain: Option<&str>, port: u16) -> SiteRecord {
    SiteRecord {
        domain: domain.map(str::to_string),
        port,
        version: "1.0.0".into(),
        basic_auth: None,
        db: None,
        www_redirect: true,
        aliases: vec![],
        noindex: false,
        route_unknown: false,
    }
}

fn route<'a>(routes: &'a [serde_json::Value], id: &str) -> Option<&'a serde_json::Value> {
    routes.iter().find(|r| r["@id"] == id)
}

#[tokio::test]
async fn reconcile_restores_missing_routes_including_panel_and_removes_stale() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        panel: Some(PanelRoute {
            host: "panel.example.test".into(),
            upstream: "unix//run/setu/http.sock".into(),
        }),
        ..AgentConfig::default()
    };
    let mut state = State::default();
    state
        .sites
        .insert("aaaaaaaa".into(), record(Some("a.example.test"), 20001));
    state
        .sites
        .insert("bbbbbbbb".into(), record(Some("b.example.test"), 20002));
    // Known site without a route (never routed, or RemoveRoute ran).
    state.sites.insert("cccccccc".into(), record(None, 20003));

    let caddy = FakeCaddy::new();
    // `a` survived with a stale port, `b` was lost with the autosave,
    // `cccccccc` and `zzzzzzzz` are stale, `foreign` is not ours.
    caddy
        .upsert_route("setu-site-aaaaaaaa", "a.example.test", "127.0.0.1:29999")
        .await
        .expect("seed a");
    caddy
        .upsert_route("setu-site-cccccccc", "c.example.test", "127.0.0.1:20003")
        .await
        .expect("seed c");
    caddy
        .upsert_route("setu-site-zzzzzzzz", "z.example.test", "127.0.0.1:20009")
        .await
        .expect("seed z");
    let foreign = serde_json::json!({"@id": "foreign", "match": [{"host": ["f.test"]}]});
    let (status, _) = caddy.admin().handle(
        "POST",
        ROUTES_PATH,
        &serde_json::to_vec(&foreign).expect("json"),
    );
    assert_eq!(status, 200);

    // Unknown leftovers are reported, never deleted.
    let unknown_dir = p.sites().join("dddddddd");
    std::fs::create_dir_all(&unknown_dir).expect("mkdir");
    let postgres = FakePostgres::new();
    postgres
        .create_or_alter("site_dddddddd", "site_dddddddd", "pw")
        .await
        .expect("db");

    let helper = FakeHelper::new();
    for _ in 0..2 {
        let report = setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
            .await
            .expect("reconcile");
        let routes = caddy.admin().routes();
        let ids: Vec<&str> = routes.iter().filter_map(|r| r["@id"].as_str()).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "no duplicate @id: {ids:?}");
        assert_eq!(
            route(&routes, "setu-site-aaaaaaaa").expect("a")["handle"][0]["upstreams"][0]["dial"],
            "127.0.0.1:20001",
            "port repaired"
        );
        assert_eq!(
            route(&routes, "setu-site-bbbbbbbb").expect("b restored")["match"][0]["host"][0],
            "b.example.test"
        );
        let panel = route(&routes, "setu-panel").expect("panel restored");
        assert_eq!(
            panel["handle"][0]["upstreams"][0]["dial"],
            "unix//run/setu/http.sock"
        );
        assert!(
            route(&routes, "setu-site-cccccccc").is_none(),
            "no domain: removed"
        );
        assert!(
            route(&routes, "setu-site-zzzzzzzz").is_none(),
            "unknown: removed"
        );
        assert!(
            route(&routes, "foreign").is_some(),
            "foreign routes untouched"
        );

        assert!(report.sites_on_disk.contains(&"dddddddd".to_string()));
        assert!(report.databases.contains(&"site_dddddddd".to_string()));
        assert_eq!(report.units.len(), 3, "one unit state per known site");
        assert!(unknown_dir.is_dir(), "unknown tree left in place");
        assert!(postgres.has_db("site_dddddddd"), "unknown db left in place");
    }
    // The helper was only asked for unit states.
    assert!(helper
        .calls()
        .iter()
        .all(|c| c.verb == setu_agent::helper::Verb::Unit && c.input["op"] == "show"));
}

/// Caddy routes are first-match: after a pass the panel route is the
/// first route of server `setu`, whether it was missing (re-added by
/// `POST`, i.e. appended) or present behind site routes (R130).
#[tokio::test]
async fn reconcile_keeps_panel_route_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        panel: Some(PanelRoute {
            host: "panel.example.test".into(),
            upstream: "unix//run/setu/http.sock".into(),
        }),
        ..AgentConfig::default()
    };
    let mut state = State::default();
    state
        .sites
        .insert("aaaaaaaa".into(), record(Some("a.example.test"), 20001));
    state
        .sites
        .insert("bbbbbbbb".into(), record(Some("b.example.test"), 20002));
    let caddy = FakeCaddy::new();
    let postgres = FakePostgres::new();
    let helper = FakeHelper::new();

    // Missing panel: a pass must not leave it appended behind the sites.
    caddy
        .upsert_route("setu-site-aaaaaaaa", "a.example.test", "127.0.0.1:20001")
        .await
        .expect("seed a");
    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let ids: Vec<String> = caddy.list_route_ids().await.expect("ids");
    assert_eq!(
        ids.first().map(String::as_str),
        Some("setu-panel"),
        "{ids:?}"
    );
    assert_eq!(ids.len(), 3, "{ids:?}");

    // Panel present but behind a site route: moved to the front, nothing lost.
    let routes = caddy.admin().routes();
    let mut reordered: Vec<serde_json::Value> = routes[1..].to_vec();
    reordered.push(routes[0].clone());
    let mut cfg = caddy.admin().config();
    cfg["apps"]["http"]["servers"]["setu"]["routes"] = serde_json::Value::Array(reordered);
    caddy.load(&cfg).await.expect("load reordered");
    assert_ne!(caddy.list_route_ids().await.expect("ids")[0], "setu-panel");
    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let ids: Vec<String> = caddy.list_route_ids().await.expect("ids");
    assert_eq!(
        ids,
        vec!["setu-panel", "setu-site-aaaaaaaa", "setu-site-bbbbbbbb"],
        "panel first, sites kept in order"
    );
}

/// An apex domain gets its `www.` redirect rebuilt, an opted-out site and a
/// subdomain get none, and the redirect of a vanished site is removed.
#[tokio::test]
async fn reconcile_serves_the_www_redirect_of_apex_domains_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        ..AgentConfig::default()
    };
    let mut state = State::default();
    state
        .sites
        .insert("aaaaaaaa".into(), record(Some("example.test"), 20001));
    let mut off = record(Some("other.test"), 20002);
    off.www_redirect = false;
    state.sites.insert("bbbbbbbb".into(), off);
    state
        .sites
        .insert("cccccccc".into(), record(Some("blog.example.test"), 20003));
    let caddy = FakeCaddy::new();
    // A redirect left by a site the state no longer has.
    caddy
        .upsert_www_route("setu-site-zzzzzzzz-www", "gone.test")
        .await
        .expect("seed");
    let (postgres, helper) = (FakePostgres::new(), FakeHelper::new());
    for _ in 0..2 {
        setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
            .await
            .expect("reconcile");
        let routes = caddy.admin().routes();
        let www = route(&routes, "setu-site-aaaaaaaa-www").expect("www route");
        assert_eq!(www["match"][0]["host"][0], "www.example.test");
        assert_eq!(www["handle"][0]["status_code"], 301);
        assert!(
            route(&routes, "setu-site-bbbbbbbb-www").is_none(),
            "opted out"
        );
        assert!(
            route(&routes, "setu-site-cccccccc-www").is_none(),
            "subdomain"
        );
        assert!(route(&routes, "setu-site-zzzzzzzz-www").is_none(), "stale");
        assert_eq!(routes.len(), 4, "3 sites + 1 www: {routes:?}");
    }
}

#[tokio::test]
async fn reconcile_restores_basic_auth_and_drops_it_when_cleared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        ..AgentConfig::default()
    };
    let hash = "$2a$14$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234";
    let mut state = State::default();
    let mut rec = record(Some("a.example.test"), 20001);
    rec.basic_auth = Some(("alice".into(), hash.into()));
    state.sites.insert("aaaaaaaa".into(), rec);
    let (caddy, helper, postgres) = (FakeCaddy::new(), FakeHelper::new(), FakePostgres::new());

    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let routes = caddy.admin().routes();
    let r = route(&routes, "setu-site-aaaaaaaa").expect("a");
    assert_eq!(r["handle"][0]["handler"], "authentication");
    assert_eq!(r["handle"][1]["handler"], "reverse_proxy");

    // Auth cleared in state: the route goes back to the plain proxy.
    state.sites.get_mut("aaaaaaaa").unwrap().basic_auth = None;
    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let routes = caddy.admin().routes();
    let r = route(&routes, "setu-site-aaaaaaaa").expect("a");
    assert_eq!(r["handle"].as_array().unwrap().len(), 1);
    assert_eq!(r["handle"][0]["handler"], "reverse_proxy");
}

/// A site that serves `www.<apex>` itself keeps that host: the apex site's
/// redirect is not built over it (Caddy routes are first-match).
#[tokio::test]
async fn reconcile_never_shadows_a_site_that_serves_the_www_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        ..AgentConfig::default()
    };
    let mut state = State::default();
    state
        .sites
        .insert("aaaaaaaa".into(), record(Some("example.test"), 20001));
    state
        .sites
        .insert("bbbbbbbb".into(), record(Some("www.example.test"), 20002));
    let caddy = FakeCaddy::new();
    // A redirect built before the second site existed.
    caddy
        .upsert_www_route("setu-site-aaaaaaaa-www", "example.test")
        .await
        .expect("seed");
    let (postgres, helper) = (FakePostgres::new(), FakeHelper::new());
    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let routes = caddy.admin().routes();
    assert!(
        route(&routes, "setu-site-aaaaaaaa-www").is_none(),
        "{routes:?}"
    );
    assert_eq!(routes.len(), 2, "the two site routes only: {routes:?}");
}

/// An upgraded agent with a pre-0.1.7 state record builds no `www.` route.
#[tokio::test]
async fn reconcile_builds_no_www_route_for_a_record_without_the_setting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        ..AgentConfig::default()
    };
    let state: State = serde_json::from_str(
        r#"{"sites":{"aaaaaaaa":{"domain":"example.test","port":20001,"version":"1"}}}"#,
    )
    .expect("old state");
    let caddy = FakeCaddy::new();
    let (postgres, helper) = (FakePostgres::new(), FakeHelper::new());
    setu_agent::reconcile::run(&state, &config, &helper, &caddy, &postgres)
        .await
        .expect("reconcile");
    let routes = caddy.admin().routes();
    assert!(
        route(&routes, "setu-site-aaaaaaaa-www").is_none(),
        "{routes:?}"
    );
}

/// S-L11: the agent started from a corrupt `state.json` (empty state).
/// The routes of the three sites whose trees are on disk stay; a route
/// of a site with no tree is still removed.
#[tokio::test]
async fn reconcile_from_a_lost_state_keeps_the_routes_of_sites_on_disk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = Paths::new(Some(dir.path().to_path_buf()));
    let config = AgentConfig {
        sites_root: p.sites(),
        state_path: p.state(),
        ..AgentConfig::default()
    };
    std::fs::create_dir_all(config.state_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&config.state_path, b"{\"sites\": [").expect("corrupt");
    let store = setu_agent::state::StateStore::open(&config.state_path);
    let state = store.snapshot();
    assert!(state.sites.is_empty());

    let caddy = FakeCaddy::new();
    let kept = [
        "setu-site-aaaaaaaa",
        "setu-site-aaaaaaaa-www",
        "setu-site-bbbbbbbb",
        "setu-site-cccccccc-alias-0",
    ];
    for (n, id) in kept.iter().chain(["setu-site-zzzzzzzz"].iter()).enumerate() {
        caddy
            .upsert_route(id, &format!("h{n}.example.test"), "127.0.0.1:20001")
            .await
            .expect("seed");
    }
    for short in ["aaaaaaaa", "bbbbbbbb", "cccccccc"] {
        std::fs::create_dir_all(p.sites().join(short)).expect("tree");
    }
    for _ in 0..2 {
        setu_agent::reconcile::run(
            &state,
            &config,
            &FakeHelper::new(),
            &caddy,
            &FakePostgres::new(),
        )
        .await
        .expect("reconcile");
        let routes = caddy.admin().routes();
        for id in kept {
            assert!(route(&routes, id).is_some(), "{id} kept");
        }
        assert!(
            route(&routes, "setu-site-zzzzzzzz").is_none(),
            "no tree: removed"
        );
    }

    // An update job (WriteUnit, SwitchVersion) records `aaaaaaaa`'s port
    // and version but not its routes: they still stay (cb52937 F1).
    store
        .update_site("aaaaaaaa", |r| r.port = 20001)
        .expect("port");
    store
        .update_site("aaaaaaaa", |r| r.version = "0.2.0".into())
        .expect("version");
    let state = store.snapshot();
    assert!(state.sites["aaaaaaaa"].route_unknown);
    setu_agent::reconcile::run(
        &state,
        &config,
        &FakeHelper::new(),
        &caddy,
        &FakePostgres::new(),
    )
    .await
    .expect("reconcile");
    let routes = caddy.admin().routes();
    for id in ["setu-site-aaaaaaaa", "setu-site-aaaaaaaa-www"] {
        assert!(route(&routes, id).is_some(), "{id} kept after an update");
    }
    // RemoveRoute's record change: the routes are known (none) now, so a
    // route left behind goes.
    store
        .update_site("aaaaaaaa", |r| {
            r.domain = None;
            r.route_unknown = false;
        })
        .expect("known");
    for _ in 0..2 {
        setu_agent::reconcile::run(
            &store.snapshot(),
            &config,
            &FakeHelper::new(),
            &caddy,
            &FakePostgres::new(),
        )
        .await
        .expect("reconcile");
        let routes = caddy.admin().routes();
        for id in ["setu-site-aaaaaaaa", "setu-site-aaaaaaaa-www"] {
            assert!(route(&routes, id).is_none(), "{id} removed once known");
        }
    }
}

#[test]
fn route_site_reads_the_short_id_of_site_routes_only() {
    use setu_agent::reconcile::route_site;
    assert_eq!(route_site("setu-site-abcd1234"), Some("abcd1234"));
    assert_eq!(route_site("setu-site-abcd1234-www"), Some("abcd1234"));
    assert_eq!(route_site("setu-site-abcd1234-alias-3"), Some("abcd1234"));
    assert_eq!(route_site("setu-site-abcd12345"), None);
    assert_eq!(route_site("setu-site-ABCD1234"), None);
    assert_eq!(route_site("setu-site-abc"), None);
    assert_eq!(route_site("setu-panel"), None);
}
