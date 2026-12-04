//! `GET/POST /api/v1/servers`, `GET/DELETE /api/v1/servers/{id}`,
//! `POST /api/v1/servers/{id}/cordon`.
//!
//! `POST` returns the one-time join token and, separately, the install
//! command for the single `setu` binary,
//! `setu agent install --control-plane <public_url>`: the token never
//! sits inside the command string; the operator passes it in
//! `SETU_JOIN_TOKEN` or on stdin (spec §7).

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use setu_common::AppError;
use utoipa::ToSchema;

use crate::auth::{audit, require_role, ClientIp, Role, Session};
use crate::state::AppState;

use super::{agent_at_least, agent_too_old_message, ApiJson, AGENT_0_1_7};

#[derive(Debug, Serialize, ToSchema)]
pub struct ServerOut {
    pub id: String,
    pub name: String,
    pub host: Option<String>,
    /// Computed on read (spec §3): `pending` until the first join, then
    /// `online` while `last_seen_at` is within 60 s, else `offline`.
    pub status: String,
    /// No new sites are placed on a cordoned server.
    pub cordoned: bool,
    /// The control plane's own box (`POST /setup/local-server`).
    pub is_control_plane: bool,
    pub last_seen_at: Option<chrono::DateTime<chrono::Utc>>,
    pub agent_version: Option<String>,
    pub arch: Option<String>,
    pub os: Option<String>,
    pub cpu_cores: Option<i32>,
    pub memory_mb: Option<i64>,
    pub disk_mb: Option<i64>,
    /// From the latest heartbeat (`null` before the first).
    pub load1: Option<f64>,
    pub mem_free_mb: Option<i64>,
    pub disk_free_mb: Option<i64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl ServerOut {
    /// The row as of `now` (the state's clock).
    pub fn from_row(s: &setu_db::Server, now: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            host: s.hostname.clone(),
            status: s.status(now).as_str().to_string(),
            cordoned: s.cordoned,
            is_control_plane: s.is_control_plane,
            last_seen_at: s.last_seen_at,
            agent_version: s.agent_version.clone(),
            arch: s.arch.clone(),
            os: s.os.clone(),
            cpu_cores: s.cpu_cores,
            memory_mb: s.memory_mb,
            disk_mb: s.disk_mb,
            load1: s.load1,
            mem_free_mb: s.mem_free_mb,
            disk_free_mb: s.disk_free_mb,
            created_at: s.created_at,
            updated_at: s.last_seen_at.unwrap_or(s.created_at),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ServerListOut {
    pub servers: Vec<ServerOut>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateServerRequest {
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreateServerResponse {
    pub server: ServerOut,
    /// Single-use join token (valid 1 hour); shown once. Pass it to the
    /// install command as `SETU_JOIN_TOKEN` or on stdin.
    pub join_token: String,
    /// `setu agent install --control-plane <public_url>` (no token).
    pub install_command: String,
}

/// `public_url` without a trailing slash (`https://panel.example`).
pub fn control_plane_url(public_url: &url::Url) -> String {
    public_url.as_str().trim_end_matches('/').to_string()
}

/// The install command for a remote server. The join token is not part
/// of it: it travels in `SETU_JOIN_TOKEN` or stdin, never on argv.
pub fn install_command(public_url: &url::Url) -> String {
    format!(
        "setu agent install --control-plane {}",
        control_plane_url(public_url)
    )
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CordonRequest {
    pub cordoned: bool,
}

/// List servers (viewer and above).
#[utoipa::path(
    get,
    path = "/api/v1/servers",
    responses(
        (status = 200, body = ServerListOut),
        (status = 401, body = super::ErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    session: Session,
) -> Result<impl IntoResponse, AppError> {
    require_role(&session, Role::Viewer).await?;
    let servers = state.db.servers().list().await?;
    Ok(Json(ServerListOut {
        servers: servers
            .iter()
            .map(|s| ServerOut::from_row(s, state.clock.now()))
            .collect(),
    }))
}

/// Register a pending server and mint its join token (operator and above).
#[utoipa::path(
    post,
    path = "/api/v1/servers",
    request_body = CreateServerRequest,
    responses(
        (status = 201, body = CreateServerResponse),
        (status = 400, body = super::ErrorBody),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    ApiJson(body): ApiJson<CreateServerRequest>,
) -> Result<impl IntoResponse, AppError> {
    let caller = require_role(&session, Role::Operator).await?;
    if body.name.trim().is_empty() {
        return Err(AppError::validation("server name must not be empty"));
    }
    let (server, join_token) = state
        .db
        .servers()
        .create_pending(body.name.trim(), false)
        .await?;
    let command = install_command(&state.config.public_url);
    audit(
        &state.db,
        Some(&caller.id),
        "server.create",
        Some(&server.id),
        ip.as_deref(),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(CreateServerResponse {
            server: ServerOut::from_row(&server, state.clock.now()),
            join_token,
            install_command: command,
        }),
    ))
}

/// One server (viewer and above).
#[utoipa::path(
    get,
    path = "/api/v1/servers/{id}",
    params(("id" = String, Path, description = "Server id")),
    responses(
        (status = 200, body = ServerOut),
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
    let server = state.db.servers().get(&id).await?;
    Ok(Json(ServerOut::from_row(&server, state.clock.now())))
}

/// Delete a server (operator and above); 409 while sites reference it.
#[utoipa::path(
    delete,
    path = "/api/v1/servers/{id}",
    params(("id" = String, Path, description = "Server id")),
    responses(
        (status = 204),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
        (status = 409, body = super::ErrorBody),
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let caller = require_role(&session, Role::Operator).await?;
    // Existence first (404 before the sites check).
    state.db.servers().get(&id).await?;
    let sites = state.db.sites().list().await?;
    if sites.iter().any(|s| s.server_id == id) {
        return Err(AppError::conflict("server still has sites"));
    }
    state.db.servers().delete(&id).await?;
    audit(
        &state.db,
        Some(&caller.id),
        "server.delete",
        Some(&id),
        ip.as_deref(),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Cordon or uncordon a server (operator and above): a cordoned server
/// takes no new sites (provision `validate` and placement refuse it);
/// its running sites are untouched.
#[utoipa::path(
    post,
    path = "/api/v1/servers/{id}/cordon",
    params(("id" = String, Path, description = "Server id")),
    request_body = CordonRequest,
    responses(
        (status = 200, body = ServerOut),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
    )
)]
pub async fn cordon(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<CordonRequest>,
) -> Result<impl IntoResponse, AppError> {
    let caller = require_role(&session, Role::Operator).await?;
    let server = state.db.servers().set_cordoned(&id, body.cordoned).await?;
    audit(
        &state.db,
        Some(&caller.id),
        if body.cordoned {
            "server.cordon"
        } else {
            "server.uncordon"
        },
        Some(&server.id),
        ip.as_deref(),
    )
    .await;
    Ok(Json(ServerOut::from_row(&server, state.clock.now())))
}

/// `POST /servers/{id}/rotate-token`: the new join token (shown once)
/// and the command to run on the server. Holds a credential: `Debug`
/// redacts it.
#[derive(Serialize, ToSchema)]
pub struct RotateTokenResponse {
    pub server: ServerOut,
    /// Single-use join token (valid 1 hour). Give it to `setu agent join`
    /// as `SETU_JOIN_TOKEN` or on stdin; the current server token keeps
    /// working until that join.
    pub join_token: String,
    /// `setu agent join` (reads the control plane from agent.toml).
    pub join_command: String,
}

impl std::fmt::Debug for RotateTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RotateTokenResponse")
            .field("server", &self.server)
            .field("join_token", &"[redacted]")
            .field("join_command", &self.join_command)
            .finish()
    }
}

/// Rotate a server's token (owner only, #8): issue a join token; the
/// server shows `rejoining` until its agent joins with it.
#[utoipa::path(
    post,
    path = "/api/v1/servers/{id}/rotate-token",
    params(("id" = String, Path, description = "Server id")),
    responses(
        (status = 200, body = RotateTokenResponse),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
        (status = 409, body = super::ErrorBody),
    )
)]
pub async fn rotate_token(
    State(state): State<AppState>,
    session: Session,
    ip: ClientIp,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let caller = require_role(&session, Role::Owner).await?;
    let (server, join_token) = state.db.servers().rotate_join_token(&id).await?;
    let tls_internal = state
        .db
        .settings()
        .get(setu_db::TLS_INTERNAL)
        .await?
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    audit(
        &state.db,
        Some(&caller.id),
        "server.rotate_token",
        Some(&server.id),
        ip.as_deref(),
    )
    .await;
    Ok(Json(RotateTokenResponse {
        server: ServerOut::from_row(&server, state.clock.now()),
        join_token,
        join_command: join_command(tls_internal),
    }))
}

/// The re-join command: under `tls internal` the agent trusts Caddy's
/// local CA, as the local-server install command does (I1).
fn join_command(tls_internal: bool) -> String {
    let mut cmd = "setu agent join".to_string();
    if tls_internal {
        cmd.push_str(" --ca ");
        cmd.push_str(super::setup::CADDY_LOCAL_CA);
    }
    cmd
}

#[derive(Debug, Deserialize)]
pub struct SystemLogsQuery {
    /// `caddy` or `agent`.
    pub unit: String,
    /// The `cursor` of the previous page; absent for the newest lines.
    pub cursor: Option<String>,
    /// Lines per page, 1 to 1000 (default 200).
    pub lines: Option<u32>,
}

/// One page of a host service's journal.
#[derive(Debug, Serialize, ToSchema)]
pub struct SystemLogsOut {
    pub lines: Vec<String>,
    /// Pass back as `cursor` to read what follows.
    pub cursor: Option<String>,
}

/// Journal of a service on the server (operator and above): `unit` is
/// `caddy` or `agent`. Poll with the returned `cursor` for new lines.
/// 400 for another unit or a malformed cursor, 502 when the agent does
/// not answer, cannot read the journal or sends an unreadable answer.
#[utoipa::path(
    get,
    path = "/api/v1/servers/{id}/logs",
    params(
        ("id" = String, Path, description = "Server id"),
        ("unit" = String, Query, description = "`caddy` or `agent`"),
        ("cursor" = Option<String>, Query, description = "Cursor of the previous page"),
        ("lines" = Option<u32>, Query, description = "Lines per page, 1 to 1000 (default 200)"),
    ),
    responses(
        (status = 200, body = SystemLogsOut),
        (status = 400, body = super::ErrorBody),
        (status = 401, body = super::ErrorBody),
        (status = 403, body = super::ErrorBody),
        (status = 404, body = super::ErrorBody),
        (status = 502, body = super::ErrorBody),
    )
)]
pub async fn logs(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    Query(q): Query<SystemLogsQuery>,
) -> Result<impl IntoResponse, AppError> {
    require_role(&session, Role::Operator).await?;
    let unit = setu_proto::SystemUnit::parse(&q.unit)
        .ok_or_else(|| AppError::validation("unit must be caddy or agent"))?;
    if let Some(c) = q.cursor.as_deref() {
        if c.is_empty() || c.len() > 512 || !setu_common::validate::no_control(c) {
            return Err(AppError::validation("invalid cursor"));
        }
    }
    let lines = q.lines.unwrap_or(200).clamp(1, 1000);
    let server = state.db.servers().get(&id).await?;
    if !agent_at_least(server.agent_version.as_deref(), AGENT_0_1_7) {
        return Err(AppError::conflict(agent_too_old_message(AGENT_0_1_7)));
    }
    let result = state
        .agent
        .call(
            &server.id,
            None,
            setu_proto::Command::FetchSystemLogs {
                unit,
                cursor: q.cursor.clone(),
                lines,
            },
        )
        .await?;
    if !result.ok {
        tracing::warn!(server = %server.id, error = ?result.error, "server logs: fetch_system_logs failed");
        return Err(AppError::agent_unreachable(
            "the agent could not read the logs",
        ));
    }
    let page: setu_proto::LogsOutput = serde_json::from_value(result.output).map_err(|e| {
        tracing::warn!(server = %server.id, error = %e, "server logs: unreadable agent answer");
        AppError::agent_unreachable("the agent's log answer could not be read")
    })?;
    // A quiet journal may name no cursor: the caller keeps its own, or
    // the next poll would start again at the newest lines. A page with
    // lines gets no old cursor, which would repeat them.
    let cursor = if page.lines.is_empty() {
        page.cursor.or(q.cursor)
    } else {
        page.cursor
    };
    Ok(Json(SystemLogsOut {
        lines: page.lines,
        cursor,
    }))
}
