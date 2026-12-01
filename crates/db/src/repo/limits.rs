//! `site_limits` repo (site limits, 2026-12-01): per-site memory and CPU
//! overrides over the site's plan. Runtime-checked queries, like
//! `site_options`. Effective limit = override, else the plan's value.

use sqlx::PgPool;

use crate::repo::jobs::{self, Job};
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

/// Plan memory, CPU and disk, then the memory and CPU overrides.
type EffectiveRow = (i32, i32, i32, Option<i32>, Option<i32>);

pub struct Limits<'a> {
    pool: &'a PgPool,
}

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

    /// Stores the site's plan and overrides and queues the [`LIMITS_JOB`]
    /// that applies them, in one transaction. The site's server row is
    /// locked and the capacity rule rechecked with the site's own current
    /// memory taken out: `conflict` naming the server's free memory when
    /// the new effective memory does not fit. `not_found` for an unknown
    /// site or plan; `conflict` when the site already has an active job.
    pub async fn change_with_job(
        &self,
        site_id: &str,
        change: &LimitsChange,
    ) -> Result<Job, AppError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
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
        let plan_memory: i32 = sqlx::query_scalar("SELECT memory_mb FROM plans WHERE id = $1")
            .bind(&change.plan_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db_error)?
            .ok_or_else(|| AppError::not_found("plan not found"))?;
        let used: i64 = sqlx::query_scalar(USED_MB_SQL)
            .bind(&server_id)
            .bind(site_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db_error)?;
        let need = i64::from(change.overrides.memory_mb.unwrap_or(plan_memory));
        if !fits(memory_mb, used, need, is_control_plane) {
            let free = crate::repo::sites::free_mb(memory_mb, used, is_control_plane)
                - crate::repo::sites::SITE_OVERHEAD_MB;
            return Err(AppError::conflict(format!(
                "server has insufficient capacity: {need} MB asked, {} MB free",
                free.max(0)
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
        let job = jobs::insert(&mut *tx, LIMITS_JOB, Some(site_id), Some(&server_id), None).await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(job)
    }
}
