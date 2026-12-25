use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use axum_login::AuthSession;
use serde_json::json;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::ApiError;
use litebin_common::export::manifest::{MANIFEST_FORMAT, MANIFEST_VERSION};
use litebin_common::types::{DeployType, Project, ProjectStatus};

use super::agent_tokens::mint_agent_token_raw;
use super::caller_user_id;
use super::types::{
    AgentTokenResponse, DirectImportAgentTokenRequest, DirectImportFailRequest, DirectImportFinalizeRequest,
    DirectImportFinalizeResponse, DirectImportPrepareRequest, DirectImportPrepareResponse,
};

/// POST /project-backup/imports/prepare — create a pending imported project.
#[utoipa::path(
    post,
    path = "/project-backup/imports/prepare",
    request_body = DirectImportPrepareRequest,
    description = "Validate an archive manifest and create a pending imported project for direct agent restore.",
    responses((status = 200, body = DirectImportPrepareResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_prepare(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportPrepareRequest>,
) -> Result<Json<DirectImportPrepareResponse>, ApiError> {
    let _user_id = caller_user_id(&auth_session, token).await?;
    let manifest = payload.manifest;
    let name = payload.name.or_else(|| manifest.project.name.clone());
    let description = payload.description.or_else(|| manifest.project.description.clone());
    if manifest.format != MANIFEST_FORMAT {
        return Err(ApiError::bad_request("unsupported archive format"));
    }
    if manifest.version != MANIFEST_VERSION {
        return Err(ApiError::bad_request(format!(
            "unsupported archive manifest v{} (expected v{MANIFEST_VERSION})",
            manifest.version
        )));
    }
    if payload.target_node_id == "local" {
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    let mut warnings =
        crate::routes::imports::validate_import_target(&state, &manifest, &payload.target_node_id).await?;
    let new_id = crate::routes::imports::allocate_and_insert_import(
        &state,
        &manifest,
        payload.new_id.as_deref(),
        name.as_deref(),
        description.as_deref(),
        &payload.target_node_id,
        &mut warnings,
    )
    .await?;
    Ok(Json(DirectImportPrepareResponse {
        project_id: new_id,
        old_project_id: manifest.project.id,
        target_node_id: payload.target_node_id,
        warnings,
    }))
}

async fn cleanup_pending_import(state: &AppState, project_id: &str) -> Result<(), ApiError> {
    let mut tx = state.db.begin().await?;
    for sql in [
        "DELETE FROM project_services WHERE project_id = ?",
        "DELETE FROM project_routes WHERE project_id = ?",
        "DELETE FROM project_volumes WHERE project_id = ?",
        "DELETE FROM project_capabilities WHERE project_id = ?",
    ] {
        sqlx::query(sql).bind(project_id).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM projects WHERE id = ? AND status = ?")
        .bind(project_id)
        .bind(ProjectStatus::Importing)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// POST /project-backup/imports/{project_id}/agent-token — mint an import-scoped token.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/agent-token",
    request_body = DirectImportAgentTokenRequest,
    description = "Mint an import-scoped agent token for a pending direct import.",
    params(("project_id" = String, Path, description = "New project ID")),
    responses((status = 200, body = AgentTokenResponse), (status = 501, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_agent_token(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportAgentTokenRequest>,
) -> Result<Json<AgentTokenResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row: Option<(Option<String>, ProjectStatus)> =
        sqlx::query_as("SELECT node_id, status FROM projects WHERE id = ? AND user_id = ?")
            .bind(&project_id)
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((node_id, status)) = row else {
        return Err(ApiError::not_found(format!("project '{project_id}' not found")));
    };
    let node_id = node_id.unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    if status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending import"));
    }
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let response = mint_agent_token_raw(&state, &node_id, vec![project_id.clone()], ttl, true, false, false).await?;
    if !response.allow_import {
        if let Err(error) = cleanup_pending_import(&state, &project_id).await {
            tracing::warn!(project = %project_id, error = %error, "failed to clean pending direct import");
        }
        return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "target agent does not support direct import"));
    }
    Ok(Json(response))
}

/// POST /project-backup/imports/{project_id}/finalize — finish a direct import.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/finalize",
    request_body = DirectImportFinalizeRequest,
    description = "Finalize a direct agent import: apply image refs, fetch compose metadata, and optionally start.",
    params(("project_id" = String, Path, description = "Imported project ID")),
    responses((status = 200, body = DirectImportFinalizeResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_finalize(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportFinalizeRequest>,
) -> Result<Json<DirectImportFinalizeResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    if project.status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending import"));
    }
    for repoint in &payload.image_repoints {
        if repoint.from.trim().is_empty() || repoint.to.trim().is_empty() {
            return Err(ApiError::bad_request("image repoint refs must be non-empty"));
        }
        sqlx::query("UPDATE projects SET image = ? WHERE id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(&project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
        sqlx::query("UPDATE project_services SET image = ? WHERE project_id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(&project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
    }
    if project.deploy_type == Some(DeployType::Compose) {
        crate::routes::manage::helpers::remote_compose_yaml(&state, &node_id, &project_id).await?;
    }
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let missing_caps = crate::capabilities::missing_for_start(&state.db, &project_id).await.unwrap_or_default();
    if !missing_caps.is_empty() {
        status::transition(&state.db, &project_id, ProjectStatus::Unconfigured, &ProjectUpdateFields::default(), None)
            .await?;
        let names: Vec<&str> = missing_caps.iter().map(|m| m.info.id.as_str()).collect();
        logs(
            &state,
            &project_id,
            &format!("import staged — grant {} in Settings → Capabilities, then start the project", names.join(", ")),
        );
        logs(&state, &project_id, "import complete");
        return Ok(Json(DirectImportFinalizeResponse { project_id, status: "unconfigured".to_string() }));
    }
    status::transition(&state.db, &project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None).await?;
    if payload.start_after {
        logs(&state, &project_id, "starting");
        match crate::routes::manage::handlers::start_project(
            axum::extract::State(state.clone()),
            axum::extract::Path(project_id.clone()),
        )
        .await
        {
            Ok(_) => logs(&state, &project_id, "started"),
            Err(e) if e.status() == StatusCode::FORBIDDEN => {
                status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Unconfigured,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await?;
                logs(&state, &project_id, e.message());
                return Ok(Json(DirectImportFinalizeResponse { project_id, status: "unconfigured".to_string() }));
            }
            Err(e) => {
                logs(&state, &project_id, &format!("start failed ({}): {}", e.status(), e.message()));
                let _ = status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
                return Err(ApiError::internal(format!("start failed ({}): {}", e.status(), e.message())));
            }
        }
    }
    crate::cloudflare_router::push_project_meta_to_agent(&node_id, &state.db, &state.node_clients, &state.config).await;
    let _ = state.route_sync_tx.send(());
    logs(&state, &project_id, "import complete");
    let status_label = if payload.start_after { "started" } else { "stopped" };
    Ok(Json(DirectImportFinalizeResponse { project_id, status: status_label.to_string() }))
}

/// POST /project-backup/imports/{project_id}/fail — mark a pending direct import failed.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/fail",
    request_body = DirectImportFailRequest,
    description = "Mark a pending direct import failed and record the error in project logs.",
    params(("project_id" = String, Path, description = "Imported project ID")),
    responses((status = 200, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_fail(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportFailRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row: Option<(ProjectStatus,)> = sqlx::query_as("SELECT status FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?;
    let Some((status,)) = row else {
        return Err(ApiError::not_found(format!("project '{project_id}' not found")));
    };
    if matches!(
        status,
        ProjectStatus::Running | ProjectStatus::Starting | ProjectStatus::Deploying | ProjectStatus::Migrating
    ) {
        return Err(ApiError::conflict("project is already running"));
    }
    let message = payload.error.trim();
    let error = if message.is_empty() { "direct import failed" } else { message };
    crate::routes::deploy::logs::push_deploy_log(&state, &project_id, &format!("import failed: {error}"));
    status::transition(&state.db, &project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None).await?;
    Ok(Json(json!({ "project_id": project_id, "status": "error" })))
}
