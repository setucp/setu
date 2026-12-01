//! `limits_update` (site limits, 2026-12-01): the site's plan or its
//! memory/CPU overrides changed (`PUT /sites/{id}/limits`, or an edit of
//! the plan it follows). The endpoint already stored the new plan and
//! overrides and checked capacity, so the job only applies them. Steps,
//! resumed from the job's cursor: `write_unit` (the drop-in with the
//! effective limits: the persistent values), `apply` (when `running`:
//! `apply_limits`, systemd `set-property --runtime`, no restart; an agent
//! older than 0.1.8 cannot decode it, so its unit is restarted instead
//! and picks the drop-in up), `finish`. An agent failure marks the site
//! `failed` with the step.

use setu_common::AppError;
use setu_proto::{agent_at_least, Command, AGENT_0_1_8};

use crate::{build_spec, load_manifest, mark_failed, server_target, site_limits, JobCtx, Steps};

/// The steps, in order.
pub const STEPS: &[&str] = &["write_unit", "apply", "finish"];

/// Write the site's unit with its effective limits and apply them.
pub async fn run(ctx: &JobCtx, site_id: &str) -> Result<(), AppError> {
    let site = ctx.db.sites().get(site_id).await?;
    let steps = Steps::run_from(ctx.cursor().await.as_deref(), STEPS);
    let manifest = load_manifest(&ctx.db, &site.app_id, &site.app_version).await?;
    let target = server_target(&ctx.db, &site.server_id).await?;
    let limits = site_limits(&ctx.db, &site.id).await?;
    let spec = build_spec(limits.clone(), &site, &manifest, target)?;
    let server = site.server_id.as_str();
    let short = site.short_id.clone();

    if let Err(e) = steps
        .run(
            ctx,
            "write_unit",
            ctx.agent_ok(server, Command::WriteUnit { site: spec }),
        )
        .await
    {
        return Err(mark_failed(ctx, site_id, "write_unit", e).await);
    }
    if site.status == "running" {
        let agent = ctx.db.servers().get(server).await?.agent_version;
        let cmd = if agent_at_least(agent.as_deref(), AGENT_0_1_8) {
            Command::ApplyLimits {
                site: short,
                limits,
            }
        } else {
            ctx.log("agent older than 0.1.8: restarting the site to apply its limits")
                .await;
            Command::Restart { site: short }
        };
        if let Err(e) = steps.run(ctx, "apply", ctx.agent_ok(server, cmd)).await {
            return Err(mark_failed(ctx, site_id, "apply", e).await);
        }
    }
    steps.run(ctx, "finish", async { Ok(()) }).await?;
    Ok(())
}
