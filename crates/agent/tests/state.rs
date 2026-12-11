// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `state.json` and `agent.toml`: round trips, the result cap, modes,
//! redacting `Debug`.

use std::os::unix::fs::PermissionsExt;

use setu_agent::state::{SiteRecord, StateStore, HELD_CAP, RECENT_CAP};
use setu_agent::{AgentConfig, State};
use setu_proto::CommandResult;

fn result(id: &str) -> CommandResult {
    CommandResult {
        id: id.to_string(),
        ok: true,
        output: serde_json::json!({"n": id}),
        log: "ok".into(),
        error: None,
    }
}

fn mode(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
}

#[test]
fn state_round_trips_and_caps_results() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("state.json");
    let store = StateStore::open(&path);
    store
        .update_site("abcd1234", |r| {
            *r = SiteRecord {
                domain: Some("a.example.test".into()),
                port: 20001,
                version: "1.2.3".into(),
                db: Some("site_abcd1234".into()),
                basic_auth: None,
                www_redirect: true,
                aliases: vec![],
                noindex: false,
                route_unknown: false,
            }
        })
        .expect("site");
    store
        .update(|s| {
            for i in 0..RECENT_CAP + 4 {
                s.push_result(result(&format!("c{i}")), false);
            }
        })
        .expect("batch");
    store
        .record_result(&result(&format!("c{}", RECENT_CAP + 4)), false)
        .expect("record");
    store.mark_posted("c10").expect("posted");
    assert_eq!(mode(&path), 0o600, "state.json is 0600");

    let back = State::load(&path).expect("load");
    assert_eq!(back, store.snapshot(), "round trip");
    assert_eq!(back.recent.len(), RECENT_CAP, "capped at {RECENT_CAP}");
    assert_eq!(
        back.recent.front().expect("front").id,
        "c5",
        "oldest dropped"
    );
    assert!(back.cached("c4").is_none());
    assert_eq!(back.cached("c1004"), Some(&result("c1004")));
    assert!(
        back.recent
            .iter()
            .find(|r| r.id == "c10")
            .expect("c10")
            .posted
    );
    assert_eq!(StateStore::open(&path).unposted().len(), RECENT_CAP - 1);
    assert_eq!(
        back.sites["abcd1234"].domain.as_deref(),
        Some("a.example.test")
    );

    // A re-recorded id replaces its entry instead of duplicating it.
    store.record_result(&result("c1004"), false).expect("again");
    assert_eq!(
        store.read(|s| s.recent.iter().filter(|r| r.id == "c1004").count()),
        1
    );
    // A read-only result is held in memory, never saved, and leaves once
    // posted (S-L8: a log page is large).
    let saved = std::fs::read(&path).expect("read");
    store.record_result(&result("ro"), true).expect("ro");
    assert!(store.cached("ro").is_some(), "kept until posted");
    assert!(store.unposted().contains(&result("ro")), "re-posted");
    assert_eq!(std::fs::read(&path).expect("read"), saved, "not saved");
    assert!(StateStore::open(&path).cached("ro").is_none());
    store.mark_posted("ro").expect("posted");
    assert!(store.cached("ro").is_none(), "dropped once posted");
    assert_eq!(std::fs::read(&path).expect("read"), saved, "not saved");
    // Held results are capped, the oldest dropped first.
    for i in 0..=HELD_CAP {
        store
            .record_result(&result(&format!("ro{i}")), true)
            .expect("ro");
    }
    assert!(store.cached("ro0").is_none(), "oldest dropped");
    assert!(store.cached(&format!("ro{HELD_CAP}")).is_some());
    // Posting the evicted one (its task still posts it) rewrites nothing:
    // no new file, same bytes (review of 5f05934, finding 1).
    let ino =
        |p: &std::path::Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let (before, bytes) = (ino(&path), std::fs::read(&path).expect("read"));
    store.mark_posted("ro0").expect("evicted");
    store.mark_posted("c10").expect("already posted");
    store.mark_posted("never-seen").expect("unknown");
    assert_eq!(ino(&path), before, "state.json not rewritten");
    assert_eq!(std::fs::read(&path).expect("read"), bytes);
    // A read-only entry an older agent saved still leaves once posted.
    store
        .update(|s| s.push_result(result("old-ro"), true))
        .expect("old");
    store.mark_posted("old-ro").expect("posted");
    assert!(store.cached("old-ro").is_none(), "dropped once posted");

    store.remove_site("abcd1234").expect("remove");
    assert!(State::load(&path).expect("load").sites.is_empty());
}

#[test]
fn agent_config_debug_redacts_token() {
    let cfg = AgentConfig {
        server_token: "setu_srv_SECRET-token".into(),
        ca: Some("/etc/setu/ca.pem".into()),
        ..AgentConfig::default()
    };
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("SECRET"), "token leaked: {dbg}");
    assert!(dbg.contains("[redacted]") && dbg.contains("ca.pem"));
}

#[test]
fn agent_toml_is_created_0600() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("etc/setu/agent.toml");
    let cfg = AgentConfig {
        control_plane: "https://panel.example.test".into(),
        server_token: "tok".into(),
        reconcile_secs: 7,
        ca: Some("/etc/setu/ca.pem".into()),
        ..AgentConfig::default()
    };
    cfg.save(&path).expect("save");
    assert_eq!(mode(&path), 0o600);
    // Overwrite keeps 0600 and leaves no temp file behind.
    cfg.save(&path).expect("save again");
    assert_eq!(mode(&path), 0o600);
    let names: Vec<String> = std::fs::read_dir(path.parent().expect("dir"))
        .expect("ls")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["agent.toml"]);
    let back = AgentConfig::load(Some(&path)).expect("load");
    assert_eq!(back.control_plane, "https://panel.example.test");
    assert_eq!(back.reconcile_secs, 7);
    assert_eq!(
        back.ca.as_deref(),
        Some(std::path::Path::new("/etc/setu/ca.pem"))
    );
    // A pre-WS7 file names the URL `control_plane_url`.
    std::fs::write(&path, "control_plane_url = \"https://old.example\"\n").expect("write");
    assert_eq!(
        AgentConfig::load(Some(&path)).expect("old").control_plane,
        "https://old.example"
    );
}

#[test]
fn www_host_follows_the_opt_out_the_apex_rule_and_other_sites() {
    use setu_agent::state::{SiteRecord, State};
    let site = |domain: &str| SiteRecord {
        domain: Some(domain.to_string()),
        port: 20001,
        www_redirect: true,
        aliases: vec![],
        ..SiteRecord::default()
    };
    let mut st = State::default();
    st.sites.insert("aaaaaaaa".into(), site("example.test"));
    st.sites
        .insert("bbbbbbbb".into(), site("blog.example.test"));
    assert_eq!(st.www_host("aaaaaaaa").as_deref(), Some("www.example.test"));
    assert_eq!(st.www_host("bbbbbbbb"), None, "subdomain");
    assert_eq!(st.www_host("zzzzzzzz"), None, "unknown site");

    // Another site serves www.example.test itself: no redirect over it.
    st.sites.insert("cccccccc".into(), site("www.example.test"));
    assert_eq!(st.www_host("aaaaaaaa"), None);
    assert_eq!(
        st.www_neighbours("cccccccc", "www.example.test"),
        ["aaaaaaaa"]
    );

    // That site goes away (its domain is cleared): the redirect is back.
    st.sites.get_mut("cccccccc").unwrap().domain = None;
    assert_eq!(st.www_host("aaaaaaaa").as_deref(), Some("www.example.test"));

    st.sites.get_mut("aaaaaaaa").unwrap().www_redirect = false;
    assert_eq!(st.www_host("aaaaaaaa"), None, "opted out");
}

#[test]
fn a_state_record_from_before_0_1_7_has_no_www_redirect() {
    use setu_agent::state::State;
    let st: State = serde_json::from_str(
        r#"{"sites":{"aaaaaaaa":{"domain":"example.test","port":20001,"version":"1"}}}"#,
    )
    .expect("old state");
    assert!(!st.sites["aaaaaaaa"].www_redirect);
    assert_eq!(st.www_host("aaaaaaaa"), None);
}

#[test]
fn live_aliases_skip_the_own_domain_other_sites_names_and_duplicates() {
    use setu_proto::{Alias, AliasMode};
    let alias = |h: &str, mode| Alias {
        host: h.to_string(),
        mode,
    };
    let mut st = State::default();
    st.sites.insert(
        "aaaaaaaa".into(),
        SiteRecord {
            domain: Some("example.test".into()),
            port: 1,
            aliases: vec![
                alias("example.test", AliasMode::Serve),
                alias("other.test", AliasMode::Serve),
                alias("taken.test", AliasMode::Redirect),
                alias("old.test", AliasMode::Redirect),
                alias("old.test", AliasMode::Serve),
                alias("bad host", AliasMode::Serve),
            ],
            ..SiteRecord::default()
        },
    );
    st.sites.insert(
        "bbbbbbbb".into(),
        SiteRecord {
            domain: Some("other.test".into()),
            port: 2,
            aliases: vec![alias("taken.test", AliasMode::Serve)],
            ..SiteRecord::default()
        },
    );
    let live: Vec<String> = st
        .live_aliases("aaaaaaaa")
        .into_iter()
        .map(|a| a.host)
        .collect();
    assert_eq!(live, vec!["old.test"]);
}

#[test]
fn an_explicit_alias_replaces_the_automatic_www_redirect() {
    use setu_proto::{Alias, AliasMode};
    let mut st = State::default();
    st.sites.insert(
        "aaaaaaaa".into(),
        SiteRecord {
            domain: Some("example.test".into()),
            port: 1,
            www_redirect: true,
            ..SiteRecord::default()
        },
    );
    assert_eq!(st.www_host("aaaaaaaa").as_deref(), Some("www.example.test"));
    st.sites.get_mut("aaaaaaaa").unwrap().aliases = vec![Alias {
        host: "www.example.test".into(),
        mode: AliasMode::Serve,
    }];
    assert_eq!(st.www_host("aaaaaaaa"), None);
}

#[test]
fn a_state_record_from_before_aliases_has_none() {
    let st: State =
        serde_json::from_str(r#"{"sites":{"aaaaaaaa":{"domain":"example.test","port":1}}}"#)
            .expect("parse");
    assert_eq!(st.sites["aaaaaaaa"].aliases, vec![]);
}

/// S-L11: a corrupt `state.json` is moved aside, not overwritten by the
/// next save, and the agent starts empty.
#[test]
fn a_corrupt_state_file_is_moved_aside_and_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("state.json");
    std::fs::write(&path, b"{\"sites\": 7}").expect("write");
    let store = StateStore::open(&path);
    assert!(store.snapshot().sites.is_empty());
    let kept: Vec<_> = std::fs::read_dir(dir.path())
        .expect("dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().into_string().expect("utf-8"))
        .filter(|n| n.starts_with("state.json.bad-"))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    store.update(|_| ()).expect("save");
    assert_eq!(
        std::fs::read(dir.path().join(&kept[0])).expect("kept"),
        b"{\"sites\": 7}",
        "the bad file survives the next save"
    );
    // A second bad start does not reuse the name.
    std::fs::write(&path, b"not json").expect("write");
    drop(StateStore::open(&path));
    let n = std::fs::read_dir(dir.path())
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("state.json.bad-")
        })
        .count();
    assert_eq!(n, 2);
}
