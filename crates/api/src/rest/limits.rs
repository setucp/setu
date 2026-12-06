//! `GET/PUT /api/v1/sites/{id}/limits` (site limits, 2026-12-01): a
//! site's memory and CPU limits, as its plan sets them with the site's
//! own overrides on top, and changing them on a running site. The PUT
//! stores the plan and overrides with a `limits_update` job in one
//! transaction (capacity rechecked under the server's lock); the job
//! rewrites the unit and applies the limits without a restart.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use setu_common::AppError;
use setu_db::{EffectiveLimits, LimitsChange, SiteLimits};
use utoipa::ToSchema;

use crate::auth::{audit, require_role, ClientIp, Role, Session};
use crate::state::AppState;

use super::sites::{require_no_running_job, JobOut};

/// The smallest memory override, in MB.
pub const MIN_MEMORY_MB: i32 = 64;

/// A site's limits as applied, and which of them are its own overrides
/// (`null`: the plan's value).
#[derive(Debug, Serialize, ToSchema)]
pub struct LimitsOut {
    pub plan_id: String,
    pub memory_mb: i32,
    pub cpu_percent: i32,
    pub disk_mb: i32,
    pub memory_override: Option<i32>,
    pub cpu_override: Option<i32>,
}

impl LimitsOut {
    pub fn new(plan_id: &str, eff: &EffectiveLimits) -> Self {
        Self {
            plan_id: plan_id.to_string(),
            memory_mb: eff.memory_mb,
            cpu_percent: eff.cpu_percent,
            disk_mb: eff.disk_mb,
            memory_override: eff.overrides.memory_mb,
            cpu_override: eff.overrides.cpu_percent,
        }
    }
}

/// `GET /sites/{id}/limits`: the limits, and what the change form needs.
#[derive(Debug, Serialize, ToSchema)]
pub struct LimitsDetailOut {
    #[serde(flatten)]
    pub limits: LimitsOut,
    /// The most memory the site could have on its server (its own current
    /// memory counted as free), in MB.
    pub room_mb: i64,
    /// The highest CPU override the server allows (100 per core).
    pub max_cpu_percent: i32,
    /// The site's highest sampled memory in the last 24 hours, in MB.
    pub peak_memory_mb_24h: Option<i64>,
}

/// `PUT /sites/{id}/limits` body; a `null` override follows the plan.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LimitsPutRequest {
    pub plan_id: String,
    #[serde(default)]
    pub memory_mb: Option<i32>,
    #[serde(default)]
    pub cpu_percent: Option<i32>,
}

/// The stored limits and the job that applies them.
#[derive(Debug, Serialize, ToSchema)]
pub struct LimitsPutResponse {
    pub limits: LimitsOut,
    pub job: JobOut,
}

/// A site's limits (viewer and above), its server's room and its 24 h
/// memory peak.
#[utoipa::path(
    get,
    path = "/api/v1/sites/{id}/limits",
    params(("id" = String, Path, description = "Site id")),
    responses(
        (status = 200, body = LimitsDetailOut),
        (status = 401, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    require_role(&session, Role::Viewer).await?;
    let site = state.db.sites().get(&id).await?;
    let limits = state.db.limits();
    let eff = limits.effective(&site.id).await?;
    let server = state.db.servers().get(&site.server_id).await?;
    let since = chrono::Utc::now() - chrono::Duration::hours(24);
    Ok(Json(LimitsDetailOut {
        limits: LimitsOut::new(&site.plan_id, &eff),
        room_mb: limits.room_mb(&site.id).await?,
        max_cpu_percent: max_cpu(server.cpu_cores),
        peak_memory_mb_24h: limits.peak_memory_mb(&site.id, since).await?,
    }))
}

/// Change a site's plan and overrides (operator and above); queues a
/// `limits_update` that applies them without a restart. 409 when the site
/// is not running or stopped, has an active job, or the new memory does
/// not fit its server; 404 for an unknown plan; 400 when the plan does not
/// allow the site's app or an override is out of range (memory
/// 64..=server memory, CPU 1..=100 per core).
#[utoipa::path(
    put,
    path = "/api/v1/sites/{id}/limits",
    params(("id" = String, Path, description = "Site id")),
    request_body = LimitsPutRequest,
    responses(
        (status = 202, body = LimitsPutResponse),
        (status = 400, body = super::ErrorBody),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
        (status = 409, body = super::ErrorBody),
    )
)]
pub async fn put(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    Path(id): Path<String>,
    super::ApiJson(body): super::ApiJson<LimitsPutRequest>,
) -> Result<impl IntoResponse, AppError> {
    let caller = require_role(&session, Role::Operator).await?;
    let site = state.db.sites().get(&id).await?;
    if site.status != "running" && site.status != "stopped" {
        return Err(AppError::conflict(format!(
            "site limits cannot change from status {}",
            site.status
        )));
    }
    require_no_running_job(&state.db, &site.id).await?;
    let plan = state.db.plans().get(&body.plan_id).await?;
    if !plan.allows(&site.app_id) {
        return Err(AppError::validation(format!(
            "plan {} does not allow app {}",
            plan.name, site.app_id
        )));
    }
    let server = state.db.servers().get(&site.server_id).await?;
    check_range(body.memory_mb, body.cpu_percent, &server)?;

    let limits = state.db.limits();
    let before = limits.effective(&site.id).await?;
    let overrides = SiteLimits {
        memory_mb: body.memory_mb,
        cpu_percent: body.cpu_percent,
    };
    let after = serde_json::json!({
        "plan_id": plan.id,
        "memory_mb": body.memory_mb.unwrap_or(plan.memory_mb),
        "cpu_percent": body.cpu_percent.unwrap_or(plan.cpu_percent),
    });
    let payload = serde_json::json!({
        "from": {
            "plan_id": site.plan_id,
            "memory_mb": before.memory_mb,
            "cpu_percent": before.cpu_percent,
        },
        "to": after,
    });
    let job = limits
        .change_with_job(
            &site.id,
            &LimitsChange {
                plan_id: plan.id.clone(),
                overrides,
            },
            Some(&payload),
        )
        .await?;
    audit(
        &state.db,
        Some(&caller.id),
        "site.limits_update",
        Some(&site.id),
        ip.as_deref(),
    )
    .await;
    let eff = limits.effective(&site.id).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(LimitsPutResponse {
            limits: LimitsOut::new(&plan.id, &eff),
            job: JobOut::from_row(&job),
        }),
    ))
}

/// 100 per core; a server that has not reported its cores gets one.
fn max_cpu(cores: Option<i32>) -> i32 {
    cores.filter(|c| *c > 0).unwrap_or(1).saturating_mul(100)
}

/// The override ranges: memory 64..=the server's memory, CPU
/// 1..=100 per core.
fn check_range(
    memory_mb: Option<i32>,
    cpu_percent: Option<i32>,
    server: &setu_db::Server,
) -> Result<(), AppError> {
    if let Some(m) = memory_mb {
        let max = server.memory_mb.unwrap_or(0);
        if m < MIN_MEMORY_MB || i64::from(m) > max {
            return Err(AppError::validation(format!(
                "memory_mb must be {MIN_MEMORY_MB}..={max} (the server's memory), got {m}"
            )));
        }
    }
    if let Some(c) = cpu_percent {
        let max = max_cpu(server.cpu_cores);
        if c < 1 || c > max {
            return Err(AppError::validation(format!(
                "cpu_percent must be 1..={max} (100 per core), got {c}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::max_cpu;

    #[test]
    fn max_cpu_is_100_per_core_and_one_core_unknown() {
        assert_eq!(max_cpu(Some(4)), 400);
        assert_eq!(max_cpu(None), 100);
        assert_eq!(max_cpu(Some(0)), 100);
    }
}
