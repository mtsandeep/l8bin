use axum::{Json, extract::State};
use axum_login::AuthSession;
use litebin_common::error::ApiError;
use litebin_common::scan::ScanContainer;
use serde::{Deserialize, Serialize};

use crate::{AppState, auth::backend::PasswordBackend};

use super::import::resolve_group_compose;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct PreviewRequest {
    pub node_id: String,
    pub project_id: String,
    pub deploy_type: litebin_common::types::DeployType,
    pub compose_working_dir: Option<String>,
    pub compose_file_found: bool,
    /// Full container data echoed back from the scan response.
    pub containers: Vec<ScanContainer>,
    pub public_service: Option<String>,
    /// Consent to stop + recreate flagged services — the preview resolves the
    /// compose the same consented import would store (runtime env baked in).
    pub allow_recreate: Option<bool>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct PreviewResponse {
    /// The compose.yaml exactly as it will be stored (build→image, absolute
    /// binds, x-litebin import metadata). Always set — a group without a
    /// compose file (single containers included) gets a reconstruction.
    pub resolved_compose: String,
    /// Compatibility findings — what differs from plain docker compose,
    /// including what changes at the first redeploy.
    pub findings: Vec<serde_json::Value>,
    /// Capabilities this compose will require on redeploy.
    pub required_capabilities: Vec<String>,
    /// Non-fatal notes from compose resolution (e.g. reconstruction fallback).
    pub warnings: Vec<String>,
}

/// Preview an import before committing: resolves the compose the same way the
/// import will store it and runs the compatibility analysis on it. No DB rows,
/// no Docker mutations — safe to call repeatedly while tweaking the review.
#[utoipa::path(
    post,
    path = "/scan/preview",
    request_body = PreviewRequest,
    description = "Resolve the compose.yaml an import would store and return its compatibility findings — what changes vs plain docker compose, and what applies from the first redeploy.",
    responses(
        (status = 200, body = PreviewResponse),
        (status = 400, description = "Compose could not be parsed or references an unknown service"),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "scan",
    security(("session_auth" = []))
)]
pub async fn preview_import(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    Json(req): Json<PreviewRequest>,
) -> Result<Json<PreviewResponse>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("not authenticated"));
    }

    let convert_single = matches!(req.deploy_type, litebin_common::types::DeployType::Image);
    let flagged: Vec<&ScanContainer> = req.containers.iter().filter(|c| !c.recreate_reasons.is_empty()).collect();
    // Single-container previews reconstruct the compose that import will store,
    // env included — capture it for the whole group.
    let env_targets: Vec<&ScanContainer> = if convert_single {
        req.containers.iter().collect()
    } else if req.allow_recreate.unwrap_or(false) {
        flagged.clone()
    } else {
        Vec::new()
    };
    let env_map = if env_targets.is_empty() {
        Default::default()
    } else {
        super::import::capture_service_envs(&state, &req.node_id, &env_targets).await
    };
    let (yaml, env_content, warnings) = resolve_group_compose(
        &state,
        &req.node_id,
        req.compose_file_found && !convert_single,
        req.compose_working_dir.as_deref(),
        &req.containers,
        &env_map,
    )
    .await;

    // Interpolate with the env the import will actually use, so findings
    // match the real deploy (${VAR}-driven ports and fields).
    let extra_env: Vec<String> = env_content
        .as_ref()
        .map(|content| {
            content
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    // Analyze with the project type the import would create (mirrors import's
    // derivation): a background project gets no ingress route and its
    // host-network finding classifies as a capability requirement, not a
    // blocking finding.
    let is_background = !req.containers.iter().any(|c| !c.ports.is_empty())
        || req.containers.iter().any(|c| c.network_mode.as_deref() == Some("host"));

    let (_compose, report) = compose_bollard::analyze_compose_yaml_for_workload_with_env(
        &yaml,
        req.public_service.as_deref(),
        Some(&req.project_id),
        is_background,
        &extra_env,
    )
    .map_err(|e| ApiError::bad_request(format!("compose compatibility error: {e}")))?;

    Ok(Json(PreviewResponse {
        resolved_compose: yaml,
        findings: report.findings.iter().map(|f| serde_json::to_value(f).unwrap_or_default()).collect(),
        required_capabilities: report.required_capabilities,
        warnings,
    }))
}
