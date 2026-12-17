//! Operator auth (spec §7): argon2id passwords, sessions in the
//! `sessions` table ([`session`]), the client IP behind Caddy or a
//! trusted proxy ([`client_ip`]), role checks, the `Origin` /
//! `Sec-Fetch-Site` guard on mutations and the audit trail.

pub mod client_ip;
pub mod session;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method},
    middleware::Next,
    response::Response,
};
use setu_common::AppError;
use setu_db::Db;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

pub use client_ip::ClientIp;
pub use session::{current_operator, require_role, Session};

use crate::state::AppState;

/// Role ordering: `owner` > `operator` > `viewer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Viewer = 1,
    Operator = 2,
    Owner = 3,
}

impl Role {
    pub fn parse(s: &str) -> Result<Self, AppError> {
        match s {
            "owner" => Ok(Self::Owner),
            "operator" => Ok(Self::Operator),
            "viewer" => Ok(Self::Viewer),
            _ => Err(AppError::validation(format!("unknown role {s}"))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Operator => "operator",
            Self::Viewer => "viewer",
        }
    }
}

/// Validate an operator email on creation: no leading, trailing, or
/// embedded whitespace, at least 3 bytes, and contains `@`.
pub fn validate_email(email: &str) -> Result<(), AppError> {
    if email.chars().any(char::is_whitespace) {
        return Err(AppError::validation("email must not contain whitespace"));
    }
    if !email.contains('@') || email.len() < 3 {
        return Err(AppError::validation("email must contain @"));
    }
    Ok(())
}

/// Hash a password with argon2id default params. The plaintext is never
/// logged; errors map to `internal` without detail.
pub fn hash_password(password: &str) -> Result<String, AppError> {
    use argon2::{
        password_hash::{rand_core::OsRng, SaltString},
        Argon2, PasswordHasher,
    };
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| {
            tracing::error!("password hashing failed: {e}");
            AppError::internal()
        })
}

/// Verify a password against a stored PHC hash. Unknown hash format is an
/// `internal` (logged); a mismatch is `unauthorized` — both without detail.
pub fn verify_password(hash: &str, password: &str) -> Result<(), AppError> {
    use argon2::{PasswordHash, PasswordVerifier};
    let parsed = PasswordHash::new(hash).map_err(|e| {
        tracing::error!("stored password hash is corrupt: {e}");
        AppError::internal()
    })?;
    argon2::Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .map_err(|_| AppError::unauthorized("invalid email or password"))
}

/// General-lane argon2 runs at once (19 MiB each). Combined with
/// [`ARGON2_KNOWN_PERMITS`], total concurrency stays at 4 (~76 MiB;
/// S-M5: unbounded, the blocking pool's 512 threads could hold ~9.7 GiB).
pub const ARGON2_GENERAL_PERMITS: usize = 3;
/// Reserved argon2 run for logins from a known address, so a flood of
/// unknown-address logins cannot starve or reject a returning operator.
pub const ARGON2_KNOWN_PERMITS: usize = 1;
/// Callers that may wait in the general lane; one more is answered 429 at once.
pub const ARGON2_QUEUE: usize = 32;
/// Callers that may wait in the known-address lane; keeps queued tasks bounded
/// while staying above the per-IP in-flight limit.
pub const ARGON2_KNOWN_QUEUE: usize = 16;

struct Argon2Lane {
    permits: Arc<Semaphore>,
    max_permits: usize,
    waiting: AtomicUsize,
    max_waiting: usize,
}

impl Argon2Lane {
    fn new(permits: usize, max_waiting: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            max_permits: permits,
            waiting: AtomicUsize::new(0),
            max_waiting,
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        what: &'static str,
        f: impl FnOnce() -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        /// Takes the caller off the waiting count however the wait ends.
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        let permit = match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) => return Err(AppError::internal()),
            Err(TryAcquireError::NoPermits) => {
                self.waiting
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n < self.max_waiting).then_some(n + 1)
                    })
                    .map_err(|_| {
                        AppError::rate_limited(
                            "too many password checks at once; try again shortly",
                        )
                    })?;
                let waiting = Waiting(&self.waiting);
                let permit = Arc::clone(&self.permits)
                    .acquire_owned()
                    .await
                    .map_err(|_| AppError::internal())?;
                drop(waiting);
                permit
            }
        };
        // The permit lives as long as the hash, even when the request that
        // asked for it is dropped first.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|e| {
            tracing::error!("{what} task failed: {e}");
            AppError::internal()
        })?
    }
}

/// Bounded argon2 execution pool shared across handlers (`Clone` shares the
/// semaphores and waiting counters).
///
/// Splits the 4-permit budget into a general lane (3 running, 32 waiting) and
/// a dedicated lane (1 running, 16 waiting) reserved for logins from an
/// address the account logged in from in the last 30 days. Peak memory stays
/// bounded at 4 concurrent hashes (~76 MiB) while a distributed flood from
/// unknown addresses cannot fill or delay the known-address lane.
#[derive(Clone)]
pub struct Argon2Pool {
    general: Arc<Argon2Lane>,
    known: Arc<Argon2Lane>,
}

impl Default for Argon2Pool {
    fn default() -> Self {
        Self::with_caps(
            ARGON2_GENERAL_PERMITS,
            ARGON2_QUEUE,
            ARGON2_KNOWN_PERMITS,
            ARGON2_KNOWN_QUEUE,
        )
    }
}

impl std::fmt::Debug for Argon2Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Argon2Pool").finish_non_exhaustive()
    }
}

impl Argon2Pool {
    /// Build a pool with explicit per-lane permit and waiting caps.
    pub fn with_caps(
        general_permits: usize,
        general_queue: usize,
        known_permits: usize,
        known_queue: usize,
    ) -> Self {
        Self {
            general: Arc::new(Argon2Lane::new(general_permits, general_queue)),
            known: Arc::new(Argon2Lane::new(known_permits, known_queue)),
        }
    }

    /// [`hash_password`] on the blocking pool in the general lane (argon2
    /// takes ~tens of ms of CPU; it must not stall a runtime worker).
    pub async fn hash_password(&self, password: &str) -> Result<String, AppError> {
        let password = password.to_string();
        self.general
            .run("password hashing", move || hash_password(&password))
            .await
    }

    /// [`verify_password`] on the blocking pool in the general lane.
    pub async fn verify_password(&self, hash: &str, password: &str) -> Result<(), AppError> {
        let (hash, password) = (hash.to_string(), password.to_string());
        self.general
            .run("password verify", move || verify_password(&hash, &password))
            .await
    }

    /// [`verify_password`] on the blocking pool in the reserved known-address
    /// lane, so a saturated general queue cannot reject or delay a returning
    /// operator.
    pub async fn verify_password_for_known_address(
        &self,
        hash: &str,
        password: &str,
    ) -> Result<(), AppError> {
        let (hash, password) = (hash.to_string(), password.to_string());
        self.known
            .run("password verify", move || verify_password(&hash, &password))
            .await
    }

    /// Acquire every general-lane permit so tests can deterministically fill
    /// the general waiting queue.
    pub async fn hold_general_permits(&self) -> Vec<OwnedSemaphorePermit> {
        let mut held = Vec::with_capacity(self.general.max_permits);
        for _ in 0..self.general.max_permits {
            if let Ok(permit) = Arc::clone(&self.general.permits).acquire_owned().await {
                held.push(permit);
            }
        }
        held
    }

    /// Callers currently waiting for a general-lane permit (tests).
    pub fn general_waiting(&self) -> usize {
        self.general.waiting.load(Ordering::Acquire)
    }
}

/// CSRF guard (spec §7): every POST/PUT/DELETE/PATCH under `/api/v1`
/// must carry an `Origin` whose scheme, host and port equal the
/// configured `public_url`, or `Sec-Fetch-Site: same-origin` (set by the
/// browser, never by page script). Anything else is 403 — including a
/// request with neither header, so a non-browser client names the panel
/// in `Origin`.
pub async fn csrf_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let is_mutating = matches!(
        req.method(),
        &Method::POST | &Method::PUT | &Method::DELETE | &Method::PATCH
    );
    if is_mutating && !same_origin(req.headers(), &state.config.public_url) {
        return Err(AppError::forbidden(
            "cross-origin request refused: Origin must match the panel URL",
        ));
    }
    Ok(next.run(req).await)
}

/// `Origin` equals `public_url`'s origin, or the browser says the
/// request is same-origin.
pub(crate) fn same_origin(headers: &HeaderMap, public_url: &url::Url) -> bool {
    let fetch_site_same = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("same-origin"));
    if fetch_site_same {
        return true;
    }
    headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .and_then(|o| url::Url::parse(o.trim()).ok())
        .is_some_and(|origin| origin_matches(&origin, public_url))
}

fn origin_matches(origin: &url::Url, public_url: &url::Url) -> bool {
    origin.scheme().eq_ignore_ascii_case(public_url.scheme())
        && match (origin.host_str(), public_url.host_str()) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
        && origin.port_or_known_default() == public_url.port_or_known_default()
}

/// Record one audit row; failures are logged, never fatal to the request.
/// `target_kind` is the action's prefix (`site.create` → `site`).
pub async fn audit(
    db: &Db,
    operator_id: Option<&str>,
    action: &str,
    target: Option<&str>,
    ip: Option<&str>,
) {
    let target_kind = target.and(action.split('.').next());
    if let Err(e) = db
        .audit()
        .record(operator_id, action, target_kind, target, ip)
        .await
    {
        tracing::error!(error = %e, "audit record failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().expect("header value"));
        }
        h
    }

    fn url(s: &str) -> url::Url {
        s.parse().expect("url parses")
    }

    #[test]
    fn origin_must_equal_public_url_origin() {
        let public = url("https://panel.example.com/");
        assert!(same_origin(
            &headers(&[("origin", "https://panel.example.com")]),
            &public
        ));
        assert!(same_origin(
            &headers(&[("origin", "https://PANEL.example.com:443")]),
            &public
        ));
        for bad in [
            "https://evil.example",
            "http://panel.example.com",
            "https://panel.example.com:8443",
            "null",
        ] {
            assert!(!same_origin(&headers(&[("origin", bad)]), &public), "{bad}");
        }
        assert!(!same_origin(&HeaderMap::new(), &public), "no headers");
    }

    #[test]
    fn sec_fetch_site_same_origin_passes_and_cross_site_does_not() {
        let public = url("http://127.0.0.1:7000");
        assert!(same_origin(
            &headers(&[("sec-fetch-site", "same-origin")]),
            &public
        ));
        assert!(!same_origin(
            &headers(&[("sec-fetch-site", "cross-site")]),
            &public
        ));
        assert!(!same_origin(
            &headers(&[("sec-fetch-site", "same-site")]),
            &public
        ));
        let ipv6 = url("http://[::1]:7000");
        assert!(same_origin(
            &headers(&[("origin", "http://[::1]:7000")]),
            &ipv6
        ));
    }

    /// Wait until `cond` becomes true, yielding to let spawned tasks enter
    /// their semaphore awaits.
    async fn wait_for(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("condition did not hold in time");
    }

    #[tokio::test]
    async fn known_lane_runs_when_general_waiting_cap_is_full_and_stays_bounded() {
        use setu_common::ErrorCode;

        let pool = Argon2Pool::with_caps(1, 2, 1, 2);
        let held_general = pool.hold_general_permits().await;
        assert_eq!(held_general.len(), 1);

        // Fill the general waiting cap (2 waiters).
        let mut waiters = Vec::new();
        for _ in 0..2 {
            let p = pool.clone();
            waiters.push(tokio::spawn(async move {
                p.general.run("test", || Ok(())).await
            }));
        }
        wait_for(|| pool.general_waiting() == 2).await;

        // A 3rd general waiter is rejected immediately with 429.
        let err = pool
            .general
            .run("test", || Ok(()))
            .await
            .expect_err("general queue full");
        assert_eq!(err.code, ErrorCode::RateLimited);

        // While the general lane is saturated, the reserved known-address lane runs.
        pool.known
            .run("test", || Ok(()))
            .await
            .expect("known lane still runs");

        // The known-address lane is also bounded so queued tasks cannot grow without bound.
        let held_known = Arc::clone(&pool.known.permits)
            .acquire_owned()
            .await
            .expect("known permit");
        let mut known_waiters = Vec::new();
        for _ in 0..2 {
            let p = pool.clone();
            known_waiters.push(tokio::spawn(
                async move { p.known.run("test", || Ok(())).await },
            ));
        }
        wait_for(|| pool.known.waiting.load(Ordering::Acquire) == 2).await;
        let err = pool
            .known
            .run("test", || Ok(()))
            .await
            .expect_err("known queue full");
        assert_eq!(err.code, ErrorCode::RateLimited);

        // Aborting a waiter drops its `Waiting` guard and frees the queue slot.
        let dropped = known_waiters.pop().expect("waiter");
        dropped.abort();
        let _ = dropped.await;
        wait_for(|| pool.known.waiting.load(Ordering::Acquire) == 1).await;

        drop(held_known);
        for w in known_waiters {
            w.await.expect("join").expect("known drained");
        }
        drop(held_general);
        for w in waiters {
            w.await.expect("join").expect("general drained");
        }
        assert_eq!(pool.general_waiting(), 0);
        assert_eq!(pool.known.waiting.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn default_pool_enforces_production_caps() {
        use setu_common::ErrorCode;

        let pool = Argon2Pool::default();
        let held_general = pool.hold_general_permits().await;
        assert_eq!(held_general.len(), ARGON2_GENERAL_PERMITS);

        let mut waiters = Vec::with_capacity(ARGON2_QUEUE);
        for _ in 0..ARGON2_QUEUE {
            let p = pool.clone();
            waiters.push(tokio::spawn(async move {
                p.general.run("test", || Ok(())).await
            }));
        }
        wait_for(|| pool.general_waiting() == ARGON2_QUEUE).await;

        let err = pool
            .general
            .run("test", || Ok(()))
            .await
            .expect_err("33rd general waiter rejected");
        assert_eq!(err.code, ErrorCode::RateLimited);

        // Known-address lane runs while the full 32-slot general queue is saturated.
        pool.known
            .run("test", || Ok(()))
            .await
            .expect("known lane runs");

        drop(held_general);
        for w in waiters {
            w.await.expect("join").expect("drained");
        }
        assert_eq!(pool.general_waiting(), 0);
    }
}
