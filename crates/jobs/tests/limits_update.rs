// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `limits_update` over [`FakeAgent`]: the unit is rewritten with the
//! effective limits, a running site gets them at runtime (or a restart on
//! an agent older than 0.1.8), and other jobs keep an override.

mod common;

use common::{ctx_with_logs, manifest_toml, setup};
use setu_db::{LimitsChange, SiteLimits};
use setu_jobs::{limits_update, provision, testing::FakeAgent, update};

async fn set_agent_version(db: &setu_db::Db, server_id: &str, version: &str) {
    db.servers()
        .heartbeat(
            server_id,
            &setu_db::HeartbeatInput {
                agent_version: version,
                boot_id: None,
                load1: 0.1,
                mem_free_mb: 4096,
                disk_free_mb: 50_000,
                metrics: &[],
            },
        )
        .await
        .unwrap();
}

/// Store overrides the way `PUT /sites/{id}/limits` does (the queued job
/// row is not claimed: the tests call the job's `run` directly).
async fn store_overrides(db: &setu_db::Db, site_id: &str, memory_mb: i32, cpu_percent: i32) {
    let site = db.sites().get(site_id).await.unwrap();
    db.limits()
        .change_with_job(
            site_id,
            &LimitsChange {
                plan_id: site.plan_id,
                overrides: SiteLimits {
                    memory_mb: Some(memory_mb),
                    cpu_percent: Some(cpu_percent),
                },
            },
            None,
        )
        .await
        .unwrap();
}

fn limits_of(cmd: &serde_json::Value, path: &str) -> (u64, u64) {
    let l = &cmd.pointer(path).unwrap();
    (
        l["memory_mb"].as_u64().unwrap(),
        l["cpu_percent"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn running_site_gets_unit_and_runtime_limits() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    set_agent_version(&fx.db, &fx.server_id, "0.1.8").await;
    let agent = FakeAgent::new();
    let (ctx, logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    let before = agent.transcript().len();
    logs.lock().unwrap().clear();

    limits_update::run(&ctx, &fx.site_id).await.expect("limits");

    assert_eq!(
        agent.transcript()[before..],
        ["write_unit", "apply_limits"].map(str::to_string)
    );
    let unit = agent.commands_of("write_unit").last().unwrap().clone();
    assert_eq!(limits_of(&unit, "/site/limits"), (384, 150));
    let apply = agent.commands_of("apply_limits").last().unwrap().clone();
    assert_eq!(limits_of(&apply, "/limits"), (384, 150));
    assert_eq!(
        *logs.lock().unwrap(),
        limits_update::STEPS
            .iter()
            .map(|s| format!("step {s}: ok"))
            .collect::<Vec<_>>()
    );
    let site = fx.db.sites().get(&fx.site_id).await.unwrap();
    assert_eq!(site.status, "running");
}

#[tokio::test]
async fn old_agent_restarts_instead() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    set_agent_version(&fx.db, &fx.server_id, "0.1.7").await;
    let agent = FakeAgent::new();
    let (ctx, logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    let before = agent.transcript().len();
    logs.lock().unwrap().clear();

    limits_update::run(&ctx, &fx.site_id).await.expect("limits");

    assert_eq!(
        agent.transcript()[before..],
        ["write_unit", "restart"].map(str::to_string)
    );
    assert!(logs
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("older than 0.1.8")));
}

#[tokio::test]
async fn stopped_site_only_rewrites_the_unit() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    set_agent_version(&fx.db, &fx.server_id, "0.1.8").await;
    let agent = FakeAgent::new();
    let (ctx, _logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    fx.db
        .sites()
        .set_status(&fx.site_id, "stopped", None)
        .await
        .unwrap();
    store_overrides(&fx.db, &fx.site_id, 256, 75).await;
    let before = agent.transcript().len();

    limits_update::run(&ctx, &fx.site_id).await.expect("limits");

    assert_eq!(agent.transcript()[before..], ["write_unit".to_string()]);
}

#[tokio::test]
async fn agent_failure_marks_the_site_with_the_step() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    set_agent_version(&fx.db, &fx.server_id, "0.1.8").await;
    let agent = FakeAgent::new();
    let (ctx, _logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    agent.fail_next("apply_limits");

    limits_update::run(&ctx, &fx.site_id)
        .await
        .expect_err("apply fails");

    let site = fx.db.sites().get(&fx.site_id).await.unwrap();
    assert_eq!(site.status, "failed");
    assert_eq!(site.failed_step.as_deref(), Some("apply"));
}

#[tokio::test]
async fn an_update_keeps_the_override() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    let agent = FakeAgent::new();
    let (ctx, _logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    let plan_unit = agent.commands_of("write_unit").last().unwrap().clone();
    assert_eq!(limits_of(&plan_unit, "/site/limits"), (512, 100), "plan");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    common::publish_version(&fx.db, &manifest_toml("0.1.1")).await;

    update::run(&ctx, &fx.site_id, "0.1.1")
        .await
        .expect("update");

    let unit = agent.commands_of("write_unit").last().unwrap().clone();
    assert_eq!(limits_of(&unit, "/site/limits"), (384, 150));
}
