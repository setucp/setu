//! `limits_update` (site limits, 2026-12-01): the site's plan or its
//! memory/CPU overrides changed (`PUT /sites/{id}/limits`, or an edit of
//! the plan it follows). The endpoint already stored the new plan and
//! overrides and checked capacity, so the job only applies them. Steps,
//! resumed from the job's cursor: `write_unit` (the drop-in with the
//! effective limits), `finish`. The drop-in is the one source of the
//! unit's limits: `write-unit` ends with `daemon-reload`, which gives a
//! running unit the new `MemoryMax`/`CPUQuota` (and its cgroup) without
//! a restart, and a stopped one takes them on its next start. No
//! `set-property` runtime override is written, so none can outlive a
//! later change. An agent failure marks the site `failed` with the step.

use setu_common::AppError;
use setu_proto::Command;

use crate::{build_spec, load_manifest, mark_failed, server_target, site_limits, JobCtx, Steps};

/// The steps, in order.
pub const STEPS: &[&str] = &["write_unit", "finish"];

/// Write the site's unit with its effective limits.
pub async fn run(ctx: &JobCtx, site_id: &str) -> Result<(), AppError> {
    let site = ctx.db.sites().get(site_id).await?;
    let steps = Steps::run_from(ctx.cursor().await.as_deref(), STEPS);
    let manifest = load_manifest(&ctx.db, &site.app_id, &site.app_version).await?;
    let target = server_target(&ctx.db, &site.server_id).await?;
    let limits = site_limits(&ctx.db, &site.id).await?;
    let spec = build_spec(limits, &site, &manifest, target)?;
    let server = site.server_id.as_str();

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
    steps.run(ctx, "finish", async { Ok(()) }).await?;
    Ok(())
}
