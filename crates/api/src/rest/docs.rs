//! OpenAPI document (utoipa), served at `GET /api/v1/openapi.json` to
//! a logged-in operator (no Swagger UI, spec §7). `setu openapi` writes
//! these exact bytes to the checked-in `openapi.json` at the workspace
//! root; the snapshot test enforces equality (`UPDATE=1` rewrites).

use axum::{http::header, response::IntoResponse};
use setu_common::AppError;
use utoipa::OpenApi;

use crate::auth::{require_role, Role, Session};

use super::aliases::{AliasItem, AliasesRequest, AliasesResponse, AliasesSetResponse};
use super::apps::{
    AppListOut, AppOut, AppSourceOut, AppVersionListOut, AppVersionOut, CheckOut, ManifestErrorOut,
    PromptListOut, PromptOut, PublishRequest, PublishResponse, ValidateRequest, ValidateResponse,
};
use super::auth::{LoginRequest, OperatorOut};
use super::backups::{
    BackupJobResponse, BackupListOut, BackupOut, ResetGetOut, ResetOut, ResetPutRequest,
};
use super::basic_auth::{
    BasicAuthGetOut, BasicAuthJobResponse, BasicAuthOut, BasicAuthPutRequest, BasicAuthRoute,
    RouteStatus,
};
use super::certificate::{CertState, CertificateOut};
use super::domain_check::DomainCheckOut;
use super::jobs::{AuditEntryOut, AuditListOut, AuditQuery, JobListOut, JobsQuery};
use super::limits::{LimitsDetailOut, LimitsOut, LimitsPutRequest, LimitsPutResponse};
use super::noindex::{NoindexRequest, NoindexResponse, NoindexSetResponse};
use super::operators::{CreateOperatorRequest, OperatorListOut, SetPasswordRequest};
use super::panel::SelfBackupOut;
use super::plans::{CreatePlanRequest, PlanLimitsIn, PlanListOut, PlanOut, UpdatePlanRequest};
use super::servers::{
    CordonRequest, CreateServerRequest, CreateServerResponse, RotateTokenResponse, ServerListOut,
    ServerOut,
};
use super::setup::{LocalServerRequest, LocalServerResponse, SetupRequest, SetupStatusOut};
use super::sites::{
    CreateSiteRequest, CreateSiteResponse, EnvEntryOut, EnvGetOut, EnvPutRequest, JobOut,
    JobResponse, RevealOut, RevealRequest, SiteDetailOut, SiteJobResponse, SiteListItemOut,
    SiteListOut, SiteMetricOut, SiteOomOut, SiteOut, UpdateSiteRequest,
};
use super::www_redirect::{WwwRedirectRequest, WwwRedirectResponse};
use super::{ErrorBody, ErrorDetail, HealthOut, ReadyOut};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Setu API",
        version = "0.1.2",
        description = "Control-plane REST API for single-binary web apps"
    ),
    paths(
        super::healthz,
        super::readyz,
        super::auth::login,
        super::auth::logout,
        super::auth::me,
        super::operators::list,
        super::operators::create,
        super::operators::set_password,
        super::operators::delete,
        super::setup::status,
        super::setup::create_owner,
        super::setup::local_server,
        super::servers::list,
        super::servers::create,
        super::servers::get,
        super::servers::delete,
        super::servers::cordon,
        super::servers::rotate_token,
        super::servers::logs,
        super::apps::list,
        super::apps::validate,
        super::apps::publish,
        super::apps::versions,
        super::apps::check,
        super::apps::clear_source,
        super::apps::version_prompts,
        super::panel::backup_status,
        super::plans::list,
        super::plans::create,
        super::plans::get,
        super::plans::update,
        super::sites::list,
        super::sites::create,
        super::sites::get,
        super::sites::restart,
        super::sites::stop,
        super::sites::start,
        super::sites::update,
        super::sites::retry,
        super::sites::delete,
        super::sites::env_get,
        super::sites::env_put,
        super::sites::env_reveal,
        super::sites::logs,
        super::backups::list,
        super::backups::create,
        super::backups::restore,
        super::certificate::get,
        super::certificate::retry,
        super::domain_check::check,
        super::basic_auth::get,
        super::basic_auth::put,
        super::basic_auth::delete,
        super::www_redirect::set,
        super::limits::get,
        super::limits::put,
        super::aliases::get,
        super::aliases::put,
        super::noindex::get,
        super::noindex::put,
        super::backups::reset_get,
        super::backups::reset_put,
        super::backups::reset_delete,
        super::backups::delete,
        super::backups::list_all,
        super::backups::delete_any,
        super::jobs::list,
        super::jobs::get,
        super::jobs::log,
        super::jobs::audit_list,
        openapi_json,
        super::agent::join,
        super::agent::commands,
        super::agent::result,
        super::agent::heartbeat,
    ),
    components(schemas(
        HealthOut,
        CertificateOut,
        CertState,
        DomainCheckOut,
        crate::dns::Finding,
        crate::dns::Level,
        ReadyOut,
        ErrorBody,
        ErrorDetail,
        LoginRequest,
        OperatorOut,
        OperatorListOut,
        CreateOperatorRequest,
        SetPasswordRequest,
        ServerOut,
        super::servers::SystemLogsOut,
        ServerListOut,
        CreateServerRequest,
        CreateServerResponse,
        CordonRequest,
        RotateTokenResponse,
        SelfBackupOut,
        SetupStatusOut,
        SetupRequest,
        LocalServerRequest,
        LocalServerResponse,
        AppOut,
        AppListOut,
        AppSourceOut,
        CheckOut,
        AppVersionOut,
        AppVersionListOut,
        ValidateRequest,
        ValidateResponse,
        ManifestErrorOut,
        PublishRequest,
        PublishResponse,
        PlanOut,
        PlanListOut,
        PlanLimitsIn,
        CreatePlanRequest,
        UpdatePlanRequest,
        SiteOut,
        SiteListOut,
        SiteListItemOut,
        PromptOut,
        PromptListOut,
        SiteDetailOut,
        SiteMetricOut,
        SiteOomOut,
        JobOut,
        JobResponse,
        RevealRequest,
        RevealOut,
        CreateSiteRequest,
        CreateSiteResponse,
        UpdateSiteRequest,
        SiteJobResponse,
        EnvEntryOut,
        EnvGetOut,
        EnvPutRequest,
        BackupOut,
        BasicAuthGetOut,
        BasicAuthJobResponse,
        AliasItem,
        AliasesRequest,
        AliasesResponse,
        AliasesSetResponse,
        NoindexRequest,
        NoindexResponse,
        NoindexSetResponse,
        WwwRedirectRequest,
        WwwRedirectResponse,
        LimitsOut,
        super::plans::PlanUpdateOut,
        LimitsDetailOut,
        LimitsPutRequest,
        LimitsPutResponse,
        BasicAuthOut,
        BasicAuthRoute,
        RouteStatus,
        BasicAuthPutRequest,
        ResetGetOut,
        ResetOut,
        ResetPutRequest,
        BackupListOut,
        BackupJobResponse,
        JobListOut,
        JobsQuery,
        AuditEntryOut,
        AuditListOut,
        AuditQuery,
        setu_proto::JoinRequest,
        setu_proto::JoinResponse,
        setu_proto::Command,
        setu_proto::CommandEnvelope,
        setu_proto::CommandResult,
        setu_proto::Heartbeat,
        setu_proto::SiteSpec,
        setu_proto::SiteMetric,
        setu_proto::OomKill,
        setu_proto::UnitState,
        setu_proto::EnvVar,
        setu_proto::Limits,
        setu_proto::BinaryRef,
    ))
)]
pub struct ApiDoc;

/// The canonical document bytes: pretty JSON plus one trailing newline.
/// Both `setu openapi` and the snapshot test use this function so the
/// checked-in file and the served document can never drift.
#[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
pub fn openapi_json_string() -> String {
    format!(
        "{}\n",
        ApiDoc::openapi()
            .to_pretty_json()
            .expect("openapi serialises")
    )
}

/// The OpenAPI document (viewer and above).
#[utoipa::path(
    get,
    path = "/api/v1/openapi.json",
    responses(
        (status = 200, description = "This API's OpenAPI 3.1 document"),
        (status = 401, body = super::ErrorBody),
    )
)]
pub async fn openapi_json(session: Session) -> Result<impl IntoResponse, AppError> {
    require_role(&session, Role::Viewer).await?;
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        openapi_json_string(),
    ))
}
