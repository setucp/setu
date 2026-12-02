// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `limits_update` over [`FakeAgent`]: the unit is rewritten with the
//! effective limits (the drop-in is the only source: `write-unit` ends with
//! `daemon-reload`, which a running unit picks up), whatever the site's
//! status, and other jobs keep an override.

mod common;

use common::{ctx_with_logs, manifest_toml, setup};
use setu_db::{LimitsChange, SiteLimits};
use setu_jobs::{lifecycle, limits_update, provision, testing::FakeAgent, update};

/// Store overrides the way `PUT /sites/{id}/limits` does. The tests call
/// the job's `run` directly, so the queued job row is closed here (else
/// the next change would meet an active job).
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
    sqlx::query("UPDATE jobs SET status = 'done' WHERE site_id = $1 AND kind = 'limits_update'")
        .bind(site_id)
        .execute(db.pool())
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
async fn running_site_gets_a_new_unit_only() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    let agent = FakeAgent::new();
    let (ctx, logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    let before = agent.transcript().len();
    logs.lock().unwrap().clear();

    limits_update::run(&ctx, &fx.site_id).await.expect("limits");

    assert_eq!(agent.transcript()[before..], ["write_unit".to_string()]);
    let unit = agent.commands_of("write_unit").last().unwrap().clone();
    assert_eq!(limits_of(&unit, "/site/limits"), (384, 150));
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

/// Review of #40 (P2): a change while the site is stopped must hold on
/// the next start. With a runtime `set-property` from an earlier change,
/// systemd's `50-*.conf` override beat the rewritten drop-in. Now every
/// change only rewrites the drop-in, so the start runs on the last one.
#[tokio::test]
async fn stop_change_start_runs_on_the_last_limits() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    let agent = FakeAgent::new();
    let (ctx, _logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 512, 100).await;
    limits_update::run(&ctx, &fx.site_id)
        .await
        .expect("while running");
    lifecycle::run(&ctx, &fx.site_id, lifecycle::Op::Stop)
        .await
        .expect("stop");
    store_overrides(&fx.db, &fx.site_id, 1024, 150).await;
    let before = agent.transcript().len();

    limits_update::run(&ctx, &fx.site_id)
        .await
        .expect("while stopped");
    lifecycle::run(&ctx, &fx.site_id, lifecycle::Op::Start)
        .await
        .expect("start");

    assert_eq!(
        agent.transcript()[before..],
        ["write_unit", "start"].map(str::to_string)
    );
    let unit = agent.commands_of("write_unit").last().unwrap().clone();
    assert_eq!(limits_of(&unit, "/site/limits"), (1024, 150));
    assert!(
        agent
            .transcript()
            .iter()
            .all(|c| c == "write_unit" || !c.contains("limits")),
        "no runtime limits command: {:?}",
        agent.transcript()
    );
    let site = fx.db.sites().get(&fx.site_id).await.unwrap();
    assert_eq!(site.status, "running");
}

#[tokio::test]
async fn agent_failure_marks_the_site_with_the_step() {
    let (_test_db, fx) = setup(&manifest_toml("0.1.0")).await;
    let agent = FakeAgent::new();
    let (ctx, _logs) = ctx_with_logs(fx.db.clone(), &agent);
    provision::run(&ctx, &fx.site_id).await.expect("provision");
    store_overrides(&fx.db, &fx.site_id, 384, 150).await;
    agent.fail_next("write_unit");

    limits_update::run(&ctx, &fx.site_id)
        .await
        .expect_err("write_unit fails");

    let site = fx.db.sites().get(&fx.site_id).await.unwrap();
    assert_eq!(site.status, "failed");
    assert_eq!(site.failed_step.as_deref(), Some("write_unit"));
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
