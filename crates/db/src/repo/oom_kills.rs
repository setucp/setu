//! `site_oom_kills` repo (0.1.10): a site's unit killed by the kernel OOM
//! killer, as the agent reads it from the journal. Runtime-checked
//! queries, so the offline `.sqlx` data does not change.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::{map_db_error, AppError};

pub struct OomKills<'a> {
    pool: &'a PgPool,
}

/// A site's OOM kills for the site page: the newest and the count over
/// the last 24 hours.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OomSummary {
    pub at: DateTime<Utc>,
    pub memory_peak_bytes: Option<i64>,
    pub count_24h: i64,
}

/// The kills of one site not yet sent to the alert webhook.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PendingOomAlert {
    pub site_id: String,
    pub site_name: String,
    pub domain: String,
    pub server_name: String,
    pub memory_limit_mb: i32,
    /// The newest unsent kill.
    pub at: DateTime<Utc>,
    pub memory_peak_bytes: Option<i64>,
    /// Unsent kills of the site (this one included).
    pub kills: i64,
}

fn interval(d: Duration) -> Result<chrono::Duration, AppError> {
    chrono::Duration::from_std(d).map_err(|_| AppError::validation("window out of range"))
}

impl<'a> OomKills<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// Store one heartbeat's kills. Short ids resolve against `server_id`'s
    /// sites only (an agent cannot report another server's site); unknown
    /// ones are dropped. A kill already stored keeps its row and gains a
    /// memory peak it lacked. Returns the number of new rows.
    pub async fn record(
        &self,
        server_id: &str,
        kills: &[setu_proto::OomKill],
    ) -> Result<u64, AppError> {
        if kills.is_empty() {
            return Ok(0);
        }
        let shorts: Vec<String> = kills.iter().map(|k| k.short_id.clone()).collect();
        let ats: Vec<DateTime<Utc>> = kills.iter().map(|k| k.at).collect();
        let peaks: Vec<Option<i64>> = kills
            .iter()
            .map(|k| {
                k.memory_peak_bytes
                    .map(|p| i64::try_from(p).unwrap_or(i64::MAX))
            })
            .collect();
        let inserted: Vec<bool> = sqlx::query_scalar(
            "INSERT INTO site_oom_kills (site_id, at, memory_peak_bytes)
             SELECT s.id, k.at, k.peak
             FROM UNNEST($2::text[], $3::timestamptz[], $4::bigint[]) AS k(short_id, at, peak)
             JOIN sites s ON s.short_id = k.short_id AND s.server_id = $1
             ON CONFLICT (site_id, at) DO UPDATE
                 SET memory_peak_bytes = COALESCE(site_oom_kills.memory_peak_bytes,
                                                  EXCLUDED.memory_peak_bytes)
             RETURNING (xmax = 0)",
        )
        .bind(server_id)
        .bind(&shorts)
        .bind(&ats)
        .bind(&peaks)
        .fetch_all(self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(inserted.into_iter().filter(|new| *new).count() as u64)
    }

    /// The site's newest kill and its kills in the 24 h before `now`;
    /// `None` when it has none in that window.
    pub async fn summary(
        &self,
        site_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OomSummary>, AppError> {
        sqlx::query_as::<_, OomSummary>(
            "SELECT at, memory_peak_bytes,
                    (SELECT count(*) FROM site_oom_kills c
                     WHERE c.site_id = $1 AND c.at > $2) AS count_24h
             FROM site_oom_kills WHERE site_id = $1 AND at > $2
             ORDER BY at DESC LIMIT 1",
        )
        .bind(site_id)
        .bind(now - chrono::Duration::hours(24))
        .fetch_optional(self.pool)
        .await
        .map_err(map_db_error)
    }

    /// Per site, the kills not yet sent that were stored at least
    /// `settle` before `now` (so a memory peak reported a beat later is
    /// in) and at most `max_age` before it, for sites whose previous
    /// alert went out more than `cool_down` ago.
    pub async fn pending_alerts(
        &self,
        now: DateTime<Utc>,
        settle: Duration,
        max_age: Duration,
        cool_down: Duration,
    ) -> Result<Vec<PendingOomAlert>, AppError> {
        sqlx::query_as::<_, PendingOomAlert>(
            "SELECT DISTINCT ON (k.site_id)
                    k.site_id, s.name AS site_name, s.domain, v.name AS server_name,
                    p.memory_mb AS memory_limit_mb, k.at, k.memory_peak_bytes,
                    count(*) OVER (PARTITION BY k.site_id) AS kills
             FROM site_oom_kills k
             JOIN sites s ON s.id = k.site_id
             JOIN servers v ON v.id = s.server_id
             JOIN plans p ON p.id = s.plan_id
             WHERE k.notified_at IS NULL
               AND k.created_at <= $1 AND k.created_at > $2
               AND NOT EXISTS (SELECT 1 FROM site_oom_kills n
                               WHERE n.site_id = k.site_id AND n.notified_at > $3)
             ORDER BY k.site_id, k.at DESC",
        )
        .bind(now - interval(settle)?)
        .bind(now - interval(max_age)?)
        .bind(now - interval(cool_down)?)
        .fetch_all(self.pool)
        .await
        .map_err(map_db_error)
    }

    /// Mark the site's unsent kills up to `through` as sent at `now`.
    pub async fn mark_notified(
        &self,
        site_id: &str,
        through: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<u64, AppError> {
        Ok(sqlx::query(
            "UPDATE site_oom_kills SET notified_at = $3
             WHERE site_id = $1 AND at <= $2 AND notified_at IS NULL",
        )
        .bind(site_id)
        .bind(through)
        .bind(now)
        .execute(self.pool)
        .await
        .map_err(map_db_error)?
        .rows_affected())
    }

    /// Delete kills older than `older_than` (the scheduler's pruning).
    pub async fn prune(&self, older_than: Duration) -> Result<u64, AppError> {
        Ok(sqlx::query("DELETE FROM site_oom_kills WHERE at < $1")
            .bind(Utc::now() - interval(older_than)?)
            .execute(self.pool)
            .await
            .map_err(map_db_error)?
            .rows_affected())
    }
}
