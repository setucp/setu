//! Shared handler state: database, sealer, config, clock, agent client,
//! the command notifier, the in-memory rate-limit tables and the log-stream
//! caps.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use setu_common::{AppError, Config, Sealer};
use setu_db::Db;
use setu_jobs::{AgentClient, Clock};

use crate::notifier::Notifier;

/// Failed logins per source IP within [`RATE_LIMIT_WINDOW`]; at
/// [`MAX_LOGIN_FAILURES`] the next attempt is rejected with 429.
const MAX_LOGIN_FAILURES: usize = 10;
const RATE_LIMIT_WINDOW: Duration = Duration::from_mins(15);
/// Hard cap on tracked IPs so a distributed scan cannot grow the map
/// without bound; the entry with the fewest live hits is evicted first
/// (ties: the one whose newest hit is oldest), never the one just counted.
const MAX_LOGIN_IPS: usize = 10_000;
/// Failed logins per account (email) within [`ACCOUNT_RATE_WINDOW`], from
/// any address (security review S-M5): a guesser rotating addresses gets
/// this many tries an hour, not ten per address. High enough that one
/// address (10 per 15 minutes) cannot reach it alone.
const MAX_ACCOUNT_FAILURES: usize = 50;
const ACCOUNT_RATE_WINDOW: Duration = Duration::from_hours(1);
/// Hard cap on tracked accounts, same eviction policy as the IP table: junk
/// emails with one hit each go before an account near its limit (review
/// 0adf3f9, 4). Keys are SHA-256 digests, 32 bytes whatever was sent
/// (review 0adf3f9, 3).
const MAX_LOGIN_ACCOUNTS: usize = 10_000;
/// Long-poll ceiling per server on `GET /agent/v1/commands` (spec §7).
/// A well-behaved agent holds one `?wait=30` request open at a time
/// (~2 polls/min); 600/min only bites a spinning client, which gets 429.
const MAX_AGENT_POLLS: usize = 600;
/// Heartbeat ceiling per server on `POST /agent/v1/heartbeat` (S-L13).
/// The agent posts one every `heartbeat_secs` (default 15, floor 5), so at
/// most 12/min; 30/min leaves room for a restart and binds a token holder.
const MAX_AGENT_HEARTBEATS: usize = 30;
/// Result ceiling per server on `POST /agent/v1/commands/{id}/result`
/// (S-L13). A result answers a delivered command. Deliveries are not
/// counted against the poll limit (a poll that delivers is forgiven); what
/// bounds them is the stream caps in `streams.rs` (8 streams per server,
/// one `fetch_logs` each per 2 s: at most 240/min) plus job commands, so
/// 600/min stays well clear. Raise this with those caps, not past them.
const MAX_AGENT_RESULTS: usize = 600;
const AGENT_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Hard cap on tracked servers, same eviction policy as the login table.
const MAX_AGENT_SERVERS: usize = 10_000;

/// State shared by every handler. `Clone` is cheap (all `Arc` inside bar
/// `Config`, which is small); `Debug` redacts the sealer and secret key
/// (via their own `Debug` impls) and never prints tokens.
#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub sealer: Sealer,
    pub config: Config,
    /// The same clock the runner and scheduler use (server status).
    pub clock: Arc<dyn Clock>,
    pub agent: Arc<dyn AgentClient>,
    /// Wakes `GET /agent/v1/commands` long polls on enqueue.
    pub notifier: Notifier,
    /// Fetches followed manifest URLs (tests swap in a fake).
    pub fetcher: Arc<dyn crate::follow::ManifestFetcher>,
    /// Looks domains up for the pre-check (tests swap in a fake).
    pub resolver: Arc<dyn crate::dns::DomainResolver>,
    /// Open site-log streams per operator and per server (S-M3).
    pub log_streams: crate::streams::LogStreams,
    /// Open job-log streams per operator and over the control plane (S-L6).
    pub job_log_streams: crate::streams::LogStreams,
    /// Bounded argon2 execution pool (general + known-address lanes, S-M5).
    pub argon2: crate::auth::Argon2Pool,
    login_failures: Arc<tokio::sync::Mutex<HashMap<IpAddr, Vec<Instant>>>>,
    account_failures: Arc<tokio::sync::Mutex<AccountLimiter>>,
    agent_polls: Arc<tokio::sync::Mutex<HashMap<String, Vec<Instant>>>>,
    agent_poll_limit: usize,
    agent_heartbeats: Arc<tokio::sync::Mutex<HashMap<String, Vec<Instant>>>>,
    agent_heartbeat_limit: usize,
    agent_results: Arc<tokio::sync::Mutex<HashMap<String, Vec<Instant>>>>,
    agent_result_limit: usize,
}

#[allow(clippy::missing_fields_in_debug)] // reviewed: kept as-is (R150)
impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("db", &self.db)
            .field("sealer", &"[redacted]")
            .field("config", &self.config)
            .field("agent", &"AgentClient")
            .finish()
    }
}

impl AppState {
    /// Build the state and start the command notifier's listener (on its
    /// own connection from `db`'s pool options), so this must run inside
    /// a tokio runtime.
    pub fn new(
        db: Db,
        sealer: Sealer,
        config: Config,
        clock: Arc<dyn Clock>,
        agent: Arc<dyn AgentClient>,
    ) -> Self {
        let notifier = Notifier::spawn(db.pool().clone());
        Self {
            db,
            sealer,
            config,
            clock,
            agent,
            notifier,
            fetcher: Arc::new(crate::follow::HttpFetcher),
            resolver: Arc::new(crate::dns::SystemResolver::default()),
            log_streams: crate::streams::LogStreams::sites(),
            job_log_streams: crate::streams::LogStreams::jobs(),
            argon2: crate::auth::Argon2Pool::default(),
            login_failures: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            account_failures: Arc::new(tokio::sync::Mutex::new(AccountLimiter::default())),
            agent_polls: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            agent_poll_limit: MAX_AGENT_POLLS,
            agent_heartbeats: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            agent_heartbeat_limit: MAX_AGENT_HEARTBEATS,
            agent_results: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            agent_result_limit: MAX_AGENT_RESULTS,
        }
    }

    /// Override the per-server poll ceiling (tests set a tiny limit to
    /// exercise the 429 path without issuing 600 requests).
    #[allow(clippy::return_self_not_must_use)] // reviewed: kept as-is (R150)
    pub fn with_agent_poll_limit(mut self, limit: usize) -> Self {
        self.agent_poll_limit = limit;
        self
    }

    /// Override the per-server heartbeat ceiling (tests).
    #[must_use]
    pub fn with_agent_heartbeat_limit(mut self, limit: usize) -> Self {
        self.agent_heartbeat_limit = limit;
        self
    }

    /// Override the per-server command-result ceiling (tests).
    #[must_use]
    pub fn with_agent_result_limit(mut self, limit: usize) -> Self {
        self.agent_result_limit = limit;
        self
    }

    /// Replace the manifest fetcher (tests serve manifests from memory).
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Arc<dyn crate::follow::ManifestFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// Replace the DNS resolver (tests answer from memory).
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn crate::dns::DomainResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Replace the argon2 pool (tests set small queue caps to exercise
    /// full-queue 429s deterministically).
    #[must_use]
    pub fn with_argon2(mut self, argon2: crate::auth::Argon2Pool) -> Self {
        self.argon2 = argon2;
        self
    }

    /// Count one password attempt for the IP *before* the password is
    /// verified, in the same critical section as the check: at
    /// [`MAX_LOGIN_FAILURES`] attempts inside the window the attempt is
    /// rejected with 429 (and not counted). Concurrent guesses therefore
    /// cannot all pass the check before any of them is recorded (I4). A
    /// success then calls [`Self::clear_login_failures`] (login) or
    /// [`Self::forgive_login_attempt`] (re-auth). Prunes expired entries
    /// and evicts the oldest IP past [`MAX_LOGIN_IPS`].
    pub async fn begin_login_attempt(&self, ip: IpAddr) -> Result<(), AppError> {
        let mut table = self.login_failures.lock().await;
        count_attempt(
            &mut table,
            &ip,
            Instant::now(),
            RATE_LIMIT_WINDOW,
            MAX_LOGIN_FAILURES,
            MAX_LOGIN_IPS,
        )
    }

    /// Count one login attempt for the account, from any address, the
    /// same way as [`Self::begin_login_attempt`]: at
    /// [`MAX_ACCOUNT_FAILURES`] inside [`ACCOUNT_RATE_WINDOW`] the attempt
    /// is rejected with 429 (S-M5). The key is a digest of the email as
    /// typed, trimmed and lowercased. `is_operator` (the email finds an
    /// account) picks the table, see [`AccountLimiter`]; the answer is the
    /// same 429 either way.
    pub async fn begin_account_attempt(
        &self,
        email: &str,
        is_operator: bool,
    ) -> Result<(), AppError> {
        self.account_failures
            .lock()
            .await
            .count(email, is_operator, Instant::now())
    }

    /// Forget failures after a successful login: the address's and the
    /// account's.
    pub async fn clear_login_failures(&self, ip: IpAddr, email: &str) {
        self.login_failures.lock().await.remove(&ip);
        self.account_failures.lock().await.forget(email);
    }

    /// Take back the newest counted attempt after a successful re-auth
    /// (env reveal, own password change) or a refusal where no password
    /// was checked: unlike a login it does not wipe earlier failures.
    pub async fn forgive_login_attempt(&self, ip: IpAddr) {
        let mut table = self.login_failures.lock().await;
        if let Some(hits) = table.get_mut(&ip) {
            hits.pop();
            if hits.is_empty() {
                table.remove(&ip);
            }
        }
    }

    /// Take back the newest counted per-account attempt when the argon2
    /// queue rejected the request before any password was checked.
    pub async fn forgive_account_attempt(&self, email: &str, is_operator: bool) {
        self.account_failures
            .lock()
            .await
            .forgive(email, is_operator);
    }

    /// Attempts currently counted for the IP (tests, diagnostics).
    pub async fn login_attempts(&self, ip: IpAddr) -> usize {
        let mut table = self.login_failures.lock().await;
        prune_table(&mut table, Instant::now(), RATE_LIMIT_WINDOW);
        table.get(&ip).map_or(0, Vec::len)
    }

    /// Attempts currently counted for the account (tests, diagnostics).
    pub async fn account_attempts(&self, email: &str) -> usize {
        self.account_failures
            .lock()
            .await
            .attempts(email, Instant::now())
    }

    /// Keys in the account limiter's two tables: (operators, unknown
    /// emails) (tests).
    pub async fn account_table_sizes(&self) -> (usize, usize) {
        let limiter = self.account_failures.lock().await;
        (limiter.operators.len(), limiter.unknown.len())
    }

    /// Take back the server's newest counted poll: it delivered a command
    /// (S-M3, review 75d1ba4, 1).
    pub async fn forgive_agent_poll(&self, server_id: &str) {
        let mut table = self.agent_polls.lock().await;
        if let Some(hits) = table.get_mut(server_id) {
            hits.pop();
            if hits.is_empty() {
                table.remove(server_id);
            }
        }
    }

    /// Count one `GET /agent/v1/commands` poll for the server, rejecting
    /// with 429 past the per-state poll limit (default [`MAX_AGENT_POLLS`])
    /// per [`AGENT_RATE_WINDOW`]. Check and record are one atomic step
    /// (every poll counts, not just failures); stale entries prune first
    /// and the oldest server evicts past [`MAX_AGENT_SERVERS`].
    pub async fn check_agent_rate(&self, server_id: &str) -> Result<(), AppError> {
        count_agent_hit(
            &self.agent_polls,
            self.agent_poll_limit,
            server_id,
            "too many agent polls; back off and retry",
        )
        .await
    }

    /// Count one `POST /agent/v1/heartbeat` for the server: 429 past the
    /// heartbeat limit (default [`MAX_AGENT_HEARTBEATS`]) per
    /// [`AGENT_RATE_WINDOW`] (S-L13). Same table rules as the polls.
    pub async fn check_agent_heartbeat_rate(&self, server_id: &str) -> Result<(), AppError> {
        count_agent_hit(
            &self.agent_heartbeats,
            self.agent_heartbeat_limit,
            server_id,
            "too many heartbeats; back off and retry",
        )
        .await
    }

    /// Count one command result for the server: 429 past the result
    /// limit (default [`MAX_AGENT_RESULTS`]) per [`AGENT_RATE_WINDOW`] (S-L13).
    pub async fn check_agent_result_rate(&self, server_id: &str) -> Result<(), AppError> {
        count_agent_hit(
            &self.agent_results,
            self.agent_result_limit,
            server_id,
            "too many command results; back off and retry",
        )
        .await
    }
}

/// Check and record one agent request in `table` as one atomic step:
/// stale entries prune first, 429 at `limit` hits per
/// [`AGENT_RATE_WINDOW`], and the server with the oldest newest hit evicts
/// past [`MAX_AGENT_SERVERS`].
async fn count_agent_hit(
    table: &tokio::sync::Mutex<HashMap<String, Vec<Instant>>>,
    limit: usize,
    server_id: &str,
    message: &'static str,
) -> Result<(), AppError> {
    let mut table = table.lock().await;
    let now = Instant::now();
    prune_agent_table(&mut table, now);
    let entry = table.entry(server_id.to_string()).or_default();
    if entry.len() >= limit {
        return Err(AppError::rate_limited(message));
    }
    entry.push(now);
    while table.len() > MAX_AGENT_SERVERS {
        let oldest = table
            .iter()
            .min_by_key(|(_, hits)| hits.iter().max().copied())
            .map(|(id, _)| id.clone());
        match oldest {
            Some(id) => {
                table.remove(&id);
            }
            None => break,
        }
    }
    Ok(())
}

/// Drop timestamps outside the rate-limit window, then drop IPs with no
/// live timestamps, so the table cannot accumulate dead entries.
fn prune_table<K>(table: &mut HashMap<K, Vec<Instant>>, now: Instant, window: Duration) {
    table.retain(|_, hits| {
        hits.retain(|t| now.duration_since(*t) < window);
        !hits.is_empty()
    });
}

/// The check-and-record step of the login limiters: prune, refuse at
/// `limit` hits inside `window` (not counted), else record `now`; past
/// `cap` keys evict, among the other keys, the one with the fewest live
/// hits (ties: whose newest hit is oldest). Evicting by age alone let a
/// flood of one-hit keys push out a key near its limit (review 0adf3f9, 4);
/// the key just counted is never the one evicted, or a full table would
/// stop counting newcomers at all.
fn count_attempt<K: std::hash::Hash + Eq + Clone>(
    table: &mut HashMap<K, Vec<Instant>>,
    key: &K,
    now: Instant,
    window: Duration,
    limit: usize,
    cap: usize,
) -> Result<(), AppError> {
    prune_table(table, now, window);
    let entry = table.entry(key.clone()).or_default();
    if entry.len() >= limit {
        return Err(AppError::rate_limited(
            "too many failed login attempts; try again later",
        ));
    }
    entry.push(now);
    while table.len() > cap {
        let oldest = table
            .iter()
            .filter(|(k, _)| *k != key)
            .min_by_key(|(_, hits)| (hits.len(), hits.iter().max().copied()))
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                table.remove(&k);
            }
            None => break,
        }
    }
    Ok(())
}

/// The per-account login counters (S-M5). An email that finds an operator
/// is counted in `operators`, which is never evicted: only real accounts
/// get a key there, so it holds at most one per operator. Any other email
/// is counted in `unknown`, capped at [`MAX_LOGIN_ACCOUNTS`] with
/// [`count_attempt`]'s eviction, where losing a key costs nothing. One
/// shared, capped table let a flood of junk keys with more hits than the
/// owner's push the owner's key out and reset its count (review e8ded1a,
/// 1).
#[derive(Default)]
struct AccountLimiter {
    operators: HashMap<AccountKey, Vec<Instant>>,
    unknown: HashMap<AccountKey, Vec<Instant>>,
}

impl AccountLimiter {
    fn count(&mut self, email: &str, is_operator: bool, now: Instant) -> Result<(), AppError> {
        let (table, cap) = if is_operator {
            (&mut self.operators, usize::MAX)
        } else {
            (&mut self.unknown, MAX_LOGIN_ACCOUNTS)
        };
        count_attempt(
            table,
            &account_key(email),
            now,
            ACCOUNT_RATE_WINDOW,
            MAX_ACCOUNT_FAILURES,
            cap,
        )
    }

    fn forgive(&mut self, email: &str, is_operator: bool) {
        let key = account_key(email);
        let table = if is_operator {
            &mut self.operators
        } else {
            &mut self.unknown
        };
        if let Some(hits) = table.get_mut(&key) {
            hits.pop();
            if hits.is_empty() {
                table.remove(&key);
            }
        }
    }

    fn forget(&mut self, email: &str) {
        let key = account_key(email);
        self.operators.remove(&key);
        self.unknown.remove(&key);
    }

    fn attempts(&mut self, email: &str, now: Instant) -> usize {
        let key = account_key(email);
        prune_table(&mut self.operators, now, ACCOUNT_RATE_WINDOW);
        prune_table(&mut self.unknown, now, ACCOUNT_RATE_WINDOW);
        self.operators.get(&key).map_or(0, Vec::len) + self.unknown.get(&key).map_or(0, Vec::len)
    }
}

/// The account limiter's key: SHA-256 of the email, trimmed and lowercased
/// (`by_email` matches the lowercased email, so every spelling that finds
/// an account has the same key).
type AccountKey = [u8; 32];

fn account_key(email: &str) -> AccountKey {
    use sha2::Digest as _;
    sha2::Sha256::digest(email.trim().to_lowercase().as_bytes()).into()
}

/// Same pruning for the per-server agent poll table (1-minute window).
fn prune_agent_table(table: &mut HashMap<String, Vec<Instant>>, now: Instant) {
    table.retain(|_, hits| {
        hits.retain(|t| now.duration_since(*t) < AGENT_RATE_WINDOW);
        !hits.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn ip(n: u8, m: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, n, m))
    }

    #[test]
    fn the_account_limit_refuses_without_counting_and_keys_by_lowercase_email() {
        let mut table: HashMap<AccountKey, Vec<Instant>> = HashMap::new();
        let now = Instant::now();
        for _ in 0..MAX_ACCOUNT_FAILURES {
            count_attempt(
                &mut table,
                &account_key(" Owner@Example.com "),
                now,
                ACCOUNT_RATE_WINDOW,
                MAX_ACCOUNT_FAILURES,
                MAX_LOGIN_ACCOUNTS,
            )
            .expect("under the limit");
        }
        let refused = count_attempt(
            &mut table,
            &account_key("owner@example.com"),
            now,
            ACCOUNT_RATE_WINDOW,
            MAX_ACCOUNT_FAILURES,
            MAX_LOGIN_ACCOUNTS,
        );
        assert!(refused.is_err(), "the 51st attempt is refused");
        assert_eq!(
            table.get(&account_key("owner@example.com")).map(Vec::len),
            Some(MAX_ACCOUNT_FAILURES),
            "a refused attempt is not counted"
        );
        // An hour later the account is free again.
        let later = now + ACCOUNT_RATE_WINDOW;
        assert!(count_attempt(
            &mut table,
            &account_key("owner@example.com"),
            later,
            ACCOUNT_RATE_WINDOW,
            MAX_ACCOUNT_FAILURES,
            MAX_LOGIN_ACCOUNTS,
        )
        .is_ok());
    }

    #[test]
    fn one_address_cannot_lock_an_account_alone() {
        // 10 per 15 minutes from one address is 40 an hour, below 50.
        let per_hour = MAX_LOGIN_FAILURES
            * usize::try_from(ACCOUNT_RATE_WINDOW.as_secs() / RATE_LIMIT_WINDOW.as_secs())
                .expect("small");
        assert!(per_hour < MAX_ACCOUNT_FAILURES, "{per_hour}");
    }

    #[test]
    fn prune_drops_expired_hits_and_empty_ips() {
        let mut table: HashMap<IpAddr, Vec<Instant>> = HashMap::new();
        let now = Instant::now();
        let old = now
            .checked_sub(RATE_LIMIT_WINDOW + Duration::from_secs(1))
            .unwrap_or_else(|| now.checked_sub(Duration::from_secs(1)).unwrap());
        table.insert(ip(0, 1), vec![old]);
        table.insert(ip(0, 2), vec![old, now]);
        prune_table(&mut table, now, RATE_LIMIT_WINDOW);
        assert!(!table.contains_key(&ip(0, 1)), "expired-only IP is dropped");
        assert_eq!(
            table.get(&ip(0, 2)).map(Vec::len),
            Some(1),
            "live hit survives, expired hit pruned"
        );
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)] // reviewed: kept as-is (R150)
    fn among_one_hit_ips_the_oldest_is_evicted() {
        let now = Instant::now();
        let mut table: HashMap<IpAddr, Vec<Instant>> = HashMap::new();
        for i in 0..MAX_LOGIN_IPS {
            // `ip(0,0)` oldest, higher octets newer (a ~10 ms span).
            let age = (MAX_LOGIN_IPS - i) as u64;
            let at = now.checked_sub(Duration::from_micros(age)).unwrap_or(now);
            table.insert(ip((i / 256) as u8, (i % 256) as u8), vec![at]);
        }
        let newcomer = IpAddr::V4(Ipv4Addr::new(10, 1, 0, 0));
        count_attempt(
            &mut table,
            &newcomer,
            now,
            RATE_LIMIT_WINDOW,
            MAX_LOGIN_FAILURES,
            MAX_LOGIN_IPS,
        )
        .expect("counted");
        assert_eq!(table.len(), MAX_LOGIN_IPS);
        assert!(!table.contains_key(&ip(0, 0)), "the oldest IP is evicted");
        assert!(table.contains_key(&newcomer), "the newcomer is kept");
    }

    /// Review 0adf3f9, 4: an account at its limit survives a flood of
    /// one-shot junk emails, and is still refused after it.
    #[test]
    fn junk_emails_do_not_evict_an_account_at_its_limit() {
        let mut table: HashMap<AccountKey, Vec<Instant>> = HashMap::new();
        let now = Instant::now();
        let count = |table: &mut HashMap<AccountKey, Vec<Instant>>, email: &str| {
            count_attempt(
                table,
                &account_key(email),
                now,
                ACCOUNT_RATE_WINDOW,
                MAX_ACCOUNT_FAILURES,
                MAX_LOGIN_ACCOUNTS,
            )
        };
        for _ in 0..MAX_ACCOUNT_FAILURES {
            count(&mut table, "owner@example.com").expect("under the limit");
        }
        for i in 0..MAX_LOGIN_ACCOUNTS {
            count(&mut table, &format!("junk{i}@example.com")).expect("one each");
        }
        assert_eq!(table.len(), MAX_LOGIN_ACCOUNTS);
        assert!(
            count(&mut table, "owner@example.com").is_err(),
            "the owner's account is still refused"
        );
    }

    /// Review e8ded1a, 1: a table full of two-hit junk keys, then the
    /// owner's guesses alternating with new junk emails: the owner's key is
    /// never evicted, so its last attempt is refused.
    #[test]
    fn alternating_junk_emails_do_not_reset_an_operators_count() {
        let mut limiter = AccountLimiter::default();
        let now = Instant::now();
        for i in 0..MAX_LOGIN_ACCOUNTS {
            for _ in 0..2 {
                limiter
                    .count(&format!("junk{i}@example.com"), false, now)
                    .expect("two each");
            }
        }
        for round in 0..MAX_ACCOUNT_FAILURES {
            limiter
                .count("owner@example.com", true, now)
                .expect("under the limit");
            limiter
                .count(&format!("new{round}@example.com"), false, now)
                .expect("a new junk email is counted");
        }
        assert_eq!(limiter.unknown.len(), MAX_LOGIN_ACCOUNTS);
        assert_eq!(
            limiter.attempts("owner@example.com", now),
            MAX_ACCOUNT_FAILURES
        );
        assert!(
            limiter.count("owner@example.com", true, now).is_err(),
            "the owner's account is refused"
        );
    }

    /// Review 0adf3f9, 3: the key is 32 bytes whatever the email's length.
    #[test]
    fn a_long_email_is_a_fixed_size_key() {
        let long = "a".repeat(2 << 20);
        assert_eq!(account_key(&long).len(), 32);
        assert_eq!(account_key(" A@B.c "), account_key("a@b.c"));
    }
}
