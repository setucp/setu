//! `POST /api/v1/auth/login`, `POST /auth/logout`, `GET /auth/me`.

use axum::{
    extract::State,
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use setu_common::{AppError, ErrorCode};
use utoipa::ToSchema;

use crate::auth::session::{clear_cookie, secure_cookies, set_cookie};
use crate::auth::{audit, current_operator, ClientIp, Session};
use crate::state::{AccountTarget, AppState};

use super::ApiJson;

/// Baked-in argon2id hash (default params, same cost as real verifies) used
/// when the email is unknown, so unknown-email timing matches a known-user
/// wrong-password attempt. The password that produced it is discarded; the
/// result is ignored — both paths return the identical 401 message below.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2V0dS1kdW1teS1zYWx0LWZpeGVk$f6zqtg+k125brfyKsldH5k7Q795A1TRva0BDSRu//Tg";

#[derive(Deserialize, ToSchema)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

// Holds a credential: `Debug` redacts the password.
impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("email", &self.email)
            .field("password", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OperatorOut {
    pub id: String,
    pub email: String,
    pub role: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl OperatorOut {
    pub fn from_row(op: &setu_db::Operator) -> Self {
        Self {
            id: op.id.clone(),
            email: op.email.clone(),
            role: op.role.clone(),
            created_at: op.created_at,
        }
    }
}

/// Log in: verify the argon2id hash, start a fresh session (a new random
/// cookie, never the one the request carried: fixation guard) and return
/// the operator. Failures count per client IP (spec §7, behind Caddy or a
/// trusted proxy the forwarded address; an IPv6 client by its /64): 10
/// within 15 minutes → 429; and per account from any address: 50 within
/// an hour → 429 (S-M5), except from an address (an IPv6 /64) the account
/// logged in from in the last 30 days.
#[utoipa::path(
    post,
    path = "/api/v1/auth/login",
    request_body = LoginRequest,
    responses(
        (status = 200, body = OperatorOut),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 429, body = super::ErrorBody),
    )
)]
pub async fn login(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    ApiJson(body): ApiJson<LoginRequest>,
) -> Result<impl IntoResponse, AppError> {
    let key = ip.limiter_key();
    // Counted before the verify, under the limiter's lock (I4).
    let ip_token = state.begin_login_attempt(key).await?;
    // And per account, from any address (S-M5). A refusal here takes this
    // request's IP charge back: the password was not tried. An address the
    // resolved operator logged in from in the last 30 days is not counted
    // per account (it keeps its own 10 per 15 minutes), so others guessing
    // at the account cannot lock its operator out. Both the known-address
    // lookup and the per-account bucket bind to the resolved `operator.id`,
    // never to the raw email string, so whitespace differences cannot cross
    // between two operators.
    let found = state.db.operators().by_email(&body.email).await?;
    let known = known_address(
        &state,
        found.as_ref().map(|op| op.id.as_str()),
        &body.email,
        &ip,
    )
    .await?;
    let account_target = found
        .as_ref()
        .map_or(AccountTarget::Unknown(&body.email), |op| {
            AccountTarget::Operator(&op.id)
        });
    let account_token = if known {
        None
    } else {
        match state.begin_account_attempt(account_target).await {
            Ok(tok) => Some(tok),
            Err(e) => {
                state.forgive_login_attempt(key, ip_token).await;
                return Err(e);
            }
        }
    };
    tracing::debug!("login attempt for {:?}", body.email);

    let fail = || AppError::unauthorized("invalid email or password");

    // Same-cost dummy verify when the email is unknown so timing matches a
    // known-user wrong-password attempt; an unknown email never uses the
    // reserved known-address lane. A full argon2 queue returns 429 and
    // refunds this request's charges (with a per-IP refund cap so one
    // address cannot repeat DB lookups without bound during overload).
    let verify = match (&found, known) {
        (Some(op), true) => {
            state
                .argon2
                .verify_password_for_known_address(&op.password_hash, &body.password)
                .await
        }
        (Some(op), false) => {
            state
                .argon2
                .verify_password(&op.password_hash, &body.password)
                .await
        }
        (None, _) => {
            state
                .argon2
                .verify_password(DUMMY_HASH, &body.password)
                .await
        }
    };
    if let Err(e) = verify {
        if e.code == ErrorCode::RateLimited {
            state.forgive_queue_rejected_login(key, ip_token).await;
            if let Some(tok) = account_token {
                state.forgive_account_attempt(account_target, tok).await;
            }
            return Err(e);
        }
        return Err(fail());
    }
    let Some(op) = found else {
        return Err(fail());
    };

    state.clear_login_failures(key, &op.id).await;
    // A session the browser already held ends here.
    if let Some(old) = session.cookie() {
        state.db.sessions().destroy(old).await?;
    }
    let cookie = state.db.sessions().create(&op.id).await?;
    audit(
        &state.db,
        Some(&op.id),
        "auth.login",
        Some(&op.email),
        ip.as_deref(),
    )
    .await;
    Ok((
        StatusCode::OK,
        [(
            header::SET_COOKIE,
            set_cookie(&cookie, secure_cookies(&state.config.public_url)),
        )],
        Json(OperatorOut::from_row(&op)),
    ))
}

/// Log out: destroy the session row and clear the cookie. Anonymous
/// callers get 401.
#[utoipa::path(
    post,
    path = "/api/v1/auth/logout",
    responses((status = 204), (status = 401, body = super::ErrorBody))
)]
pub async fn logout(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
) -> Result<impl IntoResponse, AppError> {
    let op = current_operator(&session).await?;
    if let Some(cookie) = session.cookie() {
        state.db.sessions().destroy(cookie).await?;
    }
    audit(
        &state.db,
        Some(&op.id),
        "auth.logout",
        Some(&op.email),
        ip.as_deref(),
    )
    .await;
    Ok((
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            clear_cookie(secure_cookies(&state.config.public_url)),
        )],
    ))
}

/// The current operator, or 401 when anonymous.
#[utoipa::path(
    get,
    path = "/api/v1/auth/me",
    responses(
        (status = 200, body = OperatorOut),
        (status = 401, body = super::ErrorBody),
    )
)]
pub async fn me(session: Session) -> Result<impl IntoResponse, AppError> {
    let op = current_operator(&session).await?;
    Ok(Json(OperatorOut::from_row(&op)))
}

/// How far back a login makes its address known to the account limiter.
const KNOWN_ADDRESS_DAYS: i64 = 30;
/// An email longer than this is no operator's (RFC 5321's 320 bytes): it
/// is never looked up as a known address.
const MAX_EMAIL_BYTES: usize = 320;

/// The resolved operator logged in from `ip` (its IPv4 address or IPv6 /64)
/// in the last [`KNOWN_ADDRESS_DAYS`] days, as `audit_log` records it.
/// Still issues the same `EXISTS` lookup with an empty operator id when no
/// operator matched, so DB lookup cost does not tell which emails exist.
async fn known_address(
    state: &AppState,
    operator_id: Option<&str>,
    email: &str,
    ip: &ClientIp,
) -> Result<bool, AppError> {
    if email.trim().len() > MAX_EMAIL_BYTES || ip.ip().is_none() {
        return Ok(false);
    }
    let (network, alt_network) = match ip.limiter_key() {
        std::net::IpAddr::V4(v4) => (
            format!("{v4}/32"),
            Some(format!("{}/128", v4.to_ipv6_mapped())),
        ),
        std::net::IpAddr::V6(v6) => (format!("{v6}/64"), None),
    };
    let since = chrono::Utc::now() - chrono::Duration::days(KNOWN_ADDRESS_DAYS);
    state
        .db
        .audit()
        .has_login_from_since(
            operator_id.unwrap_or(""),
            since,
            &network,
            alt_network.as_deref(),
        )
        .await
}
