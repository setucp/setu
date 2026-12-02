//! `site_limits` repo (site limits, 2026-12-01): per-site memory and CPU
//! overrides over the site's plan. Runtime-checked queries, like
//! `site_options`. Effective limit = override, else the plan's value.

use sqlx::PgPool;

use crate::repo::jobs::{self, Job};
use crate::repo::plans::{NewPlan, Plan};
use crate::repo::sites::fits;
use crate::{map_db_error, AppError};

/// The job that applies a site's limits.
pub const LIMITS_JOB: &str = "limits_update";

/// A site's overrides; `None` follows the plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SiteLimits {
    pub memory_mb: Option<i32>,
    pub cpu_percent: Option<i32>,
}

/// A site's limits as applied: the plan's values with the overrides on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveLimits {
    pub memory_mb: i32,
    pub cpu_percent: i32,
    pub disk_mb: i32,
    pub overrides: SiteLimits,
}

/// What a limits change asks for: the plan to follow and the overrides.
#[derive(Debug, Clone)]
pub struct LimitsChange {
    pub plan_id: String,
    pub overrides: SiteLimits,
}

/// The SQL sum of the effective memory of the sites on server `$1`, leaving
/// out site `$2` (NULL leaves out none).
pub(crate) const USED_MB_SQL: &str =
    "SELECT COALESCE(SUM(COALESCE(l.memory_mb, p.memory_mb)), 0)::BIGINT \
     FROM sites s JOIN plans p ON p.id = s.plan_id \
     LEFT JOIN site_limits l ON l.site_id = s.id \
     WHERE s.server_id = $1 AND s.id IS DISTINCT FROM $2";

/// Memory a site may still take on a server holding `used_mb` (the
/// site's own memory left out): the capacity rule of `fits` solved for
/// the need, never below 0.
fn room(memory_mb: Option<i64>, used_mb: i64, is_control_plane: bool) -> i64 {
    (crate::repo::sites::free_mb(memory_mb, used_mb, is_control_plane)
        - crate::repo::sites::SITE_OVERHEAD_MB)
        .max(0)
}

/// The SQL sum of the effective memory of the sites on server `$1` with
/// plan `$2` at memory `$3` (the value a plan edit is about to store).
const USED_MB_WITH_PLAN_SQL: &str = "SELECT COALESCE(SUM(COALESCE(l.memory_mb, \
            CASE WHEN s.plan_id = $2 THEN $3 ELSE p.memory_mb END)), 0)::BIGINT \
     FROM sites s JOIN plans p ON p.id = s.plan_id \
     LEFT JOIN site_limits l ON l.site_id = s.id \
     WHERE s.server_id = $1";

/// A plan edit and the `limits_update` jobs it queued.
#[derive(Debug)]
pub struct PlanUpdate {
    pub plan: Plan,
    pub jobs: Vec<Job>,
}

/// Plan memory, CPU and disk, then the memory and CPU overrides.
type EffectiveRow = (i32, i32, i32, Option<i32>, Option<i32>);

pub struct Limits<'a> {
    pool: &'a PgPool,
}

/// The sites a plan edit affects (they follow the plan and override at
/// most one of memory/CPU), whatever their status: id, name, server,
/// "has an active job", "gets a `limits_update`". A site in
/// `provisioning`/`updating` has an active job that already read the old
/// limits and would write them into its unit, so the edit waits for it
/// (409). Only `running`/`stopped` sites get a `limits_update`; any other
/// job reads the plan when it starts.
const AFFECTED_SITES_SQL: &str = "SELECT s.id, s.name, s.server_id, \
        EXISTS (SELECT 1 FROM jobs j WHERE j.site_id = s.id \
                AND j.status IN ('queued', 'running')), \
        s.status IN ('running', 'stopped') \
 FROM sites s LEFT JOIN site_limits l ON l.site_id = s.id \
 WHERE s.plan_id = $1 \
   AND (l.memory_mb IS NULL OR l.cpu_percent IS NULL) \
 ORDER BY s.id";

impl<'a> Limits<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The site's overrides (none when it has no row).
    pub async fn overrides(&self, site_id: &str) -> Result<SiteLimits, AppError> {
        let row: Option<(Option<i32>, Option<i32>)> =
            sqlx::query_as("SELECT memory_mb, cpu_percent FROM site_limits WHERE site_id = $1")
                .bind(site_id)
                .fetch_optional(self.pool)
                .await
                .map_err(map_db_error)?;
        Ok(
            row.map_or_else(SiteLimits::default, |(memory_mb, cpu_percent)| SiteLimits {
                memory_mb,
                cpu_percent,
            }),
        )
    }

    /// The site's effective limits (`not_found` for an unknown site).
    pub async fn effective(&self, site_id: &str) -> Result<EffectiveLimits, AppError> {
        let row: Option<EffectiveRow> = sqlx::query_as(
            "SELECT p.memory_mb, p.cpu_percent, p.disk_mb, l.memory_mb, l.cpu_percent \
             FROM sites s JOIN plans p ON p.id = s.plan_id \
             LEFT JOIN site_limits l ON l.site_id = s.id WHERE s.id = $1",
        )
        .bind(site_id)
        .fetch_optional(self.pool)
        .await
        .map_err(map_db_error)?;
        let (mem, cpu, disk, o_mem, o_cpu) =
            row.ok_or_else(|| AppError::not_found("site not found"))?;
        Ok(EffectiveLimits {
            memory_mb: o_mem.unwrap_or(mem),
            cpu_percent: o_cpu.unwrap_or(cpu),
            disk_mb: disk,
            overrides: SiteLimits {
                memory_mb: o_mem,
                cpu_percent: o_cpu,
            },
        })
    }

    /// The most memory the site could be given on its server: the free
    /// memory with the site's own effective memory taken out, less the
    /// per-site overhead, never below 0. `not_found` for an unknown site.
    pub async fn room_mb(&self, site_id: &str) -> Result<i64, AppError> {
        let row: Option<(String, Option<i64>, bool)> = sqlx::query_as(
            "SELECT s.server_id, v.memory_mb, v.is_control_plane \
             FROM sites s JOIN servers v ON v.id = s.server_id WHERE s.id = $1",
        )
        .bind(site_id)
        .fetch_optional(self.pool)
        .await
        .map_err(map_db_error)?;
        let (server_id, memory_mb, is_control_plane) =
            row.ok_or_else(|| AppError::not_found("site not found"))?;
        let used: i64 = sqlx::query_scalar(USED_MB_SQL)
            .bind(&server_id)
            .bind(site_id)
            .fetch_one(self.pool)
            .await
            .map_err(map_db_error)?;
        Ok(room(memory_mb, used, is_control_plane))
    }

    /// The site's highest sampled memory since `since`, in MB rounded up
    /// (`None` without samples).
    pub async fn peak_memory_mb(
        &self,
        site_id: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<i64>, AppError> {
        sqlx::query_scalar(
            "SELECT CEIL(MAX(memory_bytes) / 1048576.0)::BIGINT FROM site_metrics \
             WHERE site_id = $1 AND at >= $2",
        )
        .bind(site_id)
        .bind(since)
        .fetch_one(self.pool)
        .await
        .map_err(map_db_error)
    }

    /// Stores the site's plan and overrides and queues the [`LIMITS_JOB`]
    /// that applies them (with `payload`), in one transaction. The site's server row is
    /// locked and the capacity rule rechecked with the site's own current
    /// memory taken out: `conflict` naming the server's free memory when
    /// the new effective memory does not fit. `not_found` for an unknown
    /// site or plan; `conflict` when the site already has an active job.
    pub async fn change_with_job(
        &self,
        site_id: &str,
        change: &LimitsChange,
        payload: Option<&serde_json::Value>,
    ) -> Result<Job, AppError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        // The plan first, shared: a concurrent `update_plan` (which locks
        // the plan, then servers) waits for this change, then sees the site
        // on the plan, rechecks its server and refuses its active job; and
        // this read sees an edit that committed first. Same plan -> server
        // order as `update_plan`, so the two cannot deadlock.
        let plan_memory: i32 =
            sqlx::query_scalar("SELECT memory_mb FROM plans WHERE id = $1 FOR SHARE")
                .bind(&change.plan_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AppError::not_found("plan not found"))?;
        let server_id: String =
            sqlx::query_scalar("SELECT server_id FROM sites WHERE id = $1 FOR UPDATE")
                .bind(site_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AppError::not_found("site not found"))?;
        let (memory_mb, is_control_plane): (Option<i64>, bool) = sqlx::query_as(
            "SELECT memory_mb, is_control_plane FROM servers WHERE id = $1 FOR UPDATE",
        )
        .bind(&server_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let used: i64 = sqlx::query_scalar(USED_MB_SQL)
            .bind(&server_id)
            .bind(site_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db_error)?;
        let need = i64::from(change.overrides.memory_mb.unwrap_or(plan_memory));
        if !fits(memory_mb, used, need, is_control_plane) {
            return Err(AppError::conflict(format!(
                "server has insufficient capacity: {need} MB asked, {} MB free",
                room(memory_mb, used, is_control_plane)
            )));
        }
        sqlx::query("UPDATE sites SET plan_id = $2, updated_at = now() WHERE id = $1")
            .bind(site_id)
            .bind(&change.plan_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        let o = change.overrides;
        if o.memory_mb.is_none() && o.cpu_percent.is_none() {
            sqlx::query("DELETE FROM site_limits WHERE site_id = $1")
                .bind(site_id)
                .execute(&mut *tx)
                .await
                .map_err(map_db_error)?;
        } else {
            sqlx::query(
                "INSERT INTO site_limits (site_id, memory_mb, cpu_percent) VALUES ($1, $2, $3) \
                 ON CONFLICT (site_id) DO UPDATE \
                 SET memory_mb = EXCLUDED.memory_mb, cpu_percent = EXCLUDED.cpu_percent",
            )
            .bind(site_id)
            .bind(o.memory_mb)
            .bind(o.cpu_percent)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        let job = jobs::insert(
            &mut *tx,
            LIMITS_JOB,
            Some(site_id),
            Some(&server_id),
            payload,
        )
        .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(job)
    }

    /// Updates plan `id` and, when its memory or CPU changed, queues a
    /// [`LIMITS_JOB`] for every `running` or `stopped` site that follows
    /// it (sites overriding both values are left alone; a `failed` site
    /// picks its limits up on retry), in one transaction. A memory raise
    /// rechecks the capacity of every server holding a following site
    /// (servers locked in id order): `conflict` naming the first that does
    /// not fit. `conflict` naming a site that has an active job. Nothing
    /// is stored on a refusal; `not_found` for an unknown plan.
    pub async fn update_plan(&self, id: &str, plan: &NewPlan) -> Result<PlanUpdate, AppError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let (old_memory, old_cpu): (i32, i32) =
            sqlx::query_as("SELECT memory_mb, cpu_percent FROM plans WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AppError::not_found("plan not found"))?;
        let changed = old_memory != plan.memory_mb || old_cpu != plan.cpu_percent;
        let mut queued = Vec::new();
        if changed {
            let servers: Vec<(String, String, Option<i64>, bool)> = sqlx::query_as(
                "SELECT v.id, v.name, v.memory_mb, v.is_control_plane FROM servers v \
                 WHERE v.id IN (SELECT server_id FROM sites WHERE plan_id = $1) \
                 ORDER BY v.id FOR UPDATE OF v",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_db_error)?;
            if plan.memory_mb > old_memory {
                for (server_id, name, memory_mb, is_control_plane) in &servers {
                    let used: i64 = sqlx::query_scalar(USED_MB_WITH_PLAN_SQL)
                        .bind(server_id)
                        .bind(id)
                        .bind(plan.memory_mb)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(map_db_error)?;
                    if !fits(*memory_mb, used, 0, *is_control_plane) {
                        return Err(AppError::conflict(format!(
                            "server {name} has insufficient capacity for the plan's {} MB \
                             ({} MB of sites would run there); nothing changed",
                            plan.memory_mb, used
                        )));
                    }
                }
            }
            queued = sqlx::query_as(AFFECTED_SITES_SQL)
                .bind(id)
                .fetch_all(&mut *tx)
                .await
                .map_err(map_db_error)?;
        }
        let affected: Vec<(String, String, String, bool, bool)> = queued;
        if let Some((_, name, _, _, _)) = affected.iter().find(|r| r.3) {
            return Err(AppError::conflict(format!(
                "site {name} follows this plan and has an active job; retry when it finishes"
            )));
        }
        let updated = sqlx::query_as::<_, Plan>(
            "UPDATE plans SET name = $2, memory_mb = $3, cpu_percent = $4, disk_mb = $5, \
                              allowed_app_ids = $6, updated_at = now() \
             WHERE id = $1 \
             RETURNING id, name, memory_mb, cpu_percent, disk_mb, allowed_app_ids, \
                       created_at, updated_at",
        )
        .bind(id)
        .bind(&plan.name)
        .bind(plan.memory_mb)
        .bind(plan.cpu_percent)
        .bind(plan.disk_mb)
        .bind(plan.allowed_app_ids.as_deref())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let payload = serde_json::json!({
            "from": { "plan_id": id, "memory_mb": old_memory, "cpu_percent": old_cpu },
            "to": { "plan_id": id, "memory_mb": plan.memory_mb, "cpu_percent": plan.cpu_percent },
            "reason": "plan edited",
        });
        let rows: Vec<_> = affected.into_iter().filter(|r| r.4).collect();
        let mut jobs_out = Vec::with_capacity(rows.len());
        for (site_id, _, server_id, _, _) in &rows {
            jobs_out.push(
                jobs::insert(
                    &mut *tx,
                    LIMITS_JOB,
                    Some(site_id),
                    Some(server_id),
                    Some(&payload),
                )
                .await?,
            );
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(PlanUpdate {
            plan: updated,
            jobs: jobs_out,
        })
    }
}
