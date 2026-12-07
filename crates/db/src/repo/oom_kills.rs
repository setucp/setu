//! `site_oom_kills` repo (0.1.11): a site's unit killed by the kernel OOM
//! killer, as the agent reads it from the journal. Runtime-checked
//! queries, so the offline `.sqlx` data does not change.

use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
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
    /// The site's memory limit: its override, else its plan's.
    pub memory_limit_mb: i32,
    /// The newest unsent kill.
    pub at: DateTime<Utc>,
    pub memory_peak_bytes: Option<i64>,
    /// Unsent kills of the site (this one included).
    pub kills: i64,
    /// The query's cutoff: the kills counted are those stored up to this
    /// time ([`OomKills::mark_notified`] marks by it).
    pub stored_through: DateTime<Utc>,
}

/// The oldest kill [`OomKills::record`] takes: the agent's 24 h lookback
/// plus slack for a late heartbeat.
pub const RECORD_PAST: Duration = Duration::from_mins(24 * 60 + 10);
/// The furthest ahead of the control plane's clock a kill may be (clock
/// skew between agent and control plane).
pub const RECORD_AHEAD: Duration = Duration::from_mins(5);

/// One kill as stored: short id, journal time, memory peak.
type Row<'k> = (&'k str, DateTime<Utc>, Option<i64>);

/// `kills` deduplicated on `(short_id, at)`, inside the record window
/// around `now`, newest [`setu_proto::MAX_OOM_KILLS_PER_HEARTBEAT`] kept,
/// oldest first. `at` is truncated to whole microseconds first, as sqlx
/// does when it binds a `timestamptz`, so two times that Postgres stores
/// as one are one key here (otherwise the upsert would hit one row twice).
fn bounded(kills: &[setu_proto::OomKill], now: DateTime<Utc>) -> Result<Vec<Row<'_>>, AppError> {
    let oldest = now - interval(RECORD_PAST)?;
    let newest = now + interval(RECORD_AHEAD)?;
    let mut rows: std::collections::BTreeMap<(DateTime<Utc>, &str), Option<i64>> =
        std::collections::BTreeMap::new();
    for k in kills {
        let at = k.at.trunc_subsecs(6);
        if at < oldest || at > newest {
            continue;
        }
        let peak = k
            .memory_peak_bytes
            .map(|p| i64::try_from(p).unwrap_or(i64::MAX));
        let slot = rows.entry((at, k.short_id.as_str())).or_default();
        *slot = slot.or(peak);
    }
    let skip = rows
        .len()
        .saturating_sub(setu_proto::MAX_OOM_KILLS_PER_HEARTBEAT);
    Ok(rows
        .into_iter()
        .skip(skip)
        .map(|((at, short), peak)| (short, at, peak))
        .collect())
}

fn interval(d: Duration) -> Result<chrono::Duration, AppError> {
    chrono::Duration::from_std(d).map_err(|_| AppError::validation("window out of range"))
}

impl<'a> OomKills<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// Store one heartbeat's kills, received at `now` (the app clock, also
    /// the rows' `created_at`). Short ids resolve against `server_id`'s
    /// sites only (an agent cannot report another server's site); unknown
    /// ones are dropped. The list is bounded first: a `(short_id, at)`
    /// pair counts once (with its peak, if any copy has one), a kill
    /// outside [`RECORD_PAST`] before `now` to [`RECORD_AHEAD`] after it
    /// is dropped, and of more than
    /// [`setu_proto::MAX_OOM_KILLS_PER_HEARTBEAT`] the newest are kept. A
    /// kill already stored keeps its row and gains a memory peak it
    /// lacked. Returns the number of new rows.
    pub async fn record(
        &self,
        server_id: &str,
        kills: &[setu_proto::OomKill],
        now: DateTime<Utc>,
    ) -> Result<u64, AppError> {
        let kills = bounded(kills, now)?;
        if kills.is_empty() {
            return Ok(0);
        }
        let shorts: Vec<&str> = kills.iter().map(|k| k.0).collect();
        let ats: Vec<DateTime<Utc>> = kills.iter().map(|k| k.1).collect();
        let peaks: Vec<Option<i64>> = kills.iter().map(|k| k.2).collect();
        let inserted: Vec<bool> = sqlx::query_scalar(
            "INSERT INTO site_oom_kills (site_id, at, memory_peak_bytes, created_at)
             SELECT s.id, k.at, k.peak, $5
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
        .bind(now)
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
                    COALESCE(l.memory_mb, p.memory_mb) AS memory_limit_mb,
                    k.at, k.memory_peak_bytes,
                    count(*) OVER (PARTITION BY k.site_id) AS kills,
                    $1::timestamptz AS stored_through
             FROM site_oom_kills k
             JOIN sites s ON s.id = k.site_id
             JOIN servers v ON v.id = s.server_id
             JOIN plans p ON p.id = s.plan_id
             LEFT JOIN site_limits l ON l.site_id = s.id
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

    /// Mark the site's unsent kills stored up to `stored_through` (a
    /// [`PendingOomAlert`]'s cutoff, so a kill stored after that query is
    /// left for the next alert whatever its journal time) as sent at `now`.
    pub async fn mark_notified(
        &self,
        site_id: &str,
        stored_through: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<u64, AppError> {
        Ok(sqlx::query(
            "UPDATE site_oom_kills SET notified_at = $3
             WHERE site_id = $1 AND created_at <= $2 AND notified_at IS NULL",
        )
        .bind(site_id)
        .bind(stored_through)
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
