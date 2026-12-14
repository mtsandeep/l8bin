use axum::{
    Json,
    extract::{Path, State},
};
use axum_login::AuthSession;
use litebin_common::error::ApiError;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::AppState;
use crate::auth::backend::PasswordBackend;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateRouteRequest {
    pub route_type: String, // "path" or "alias"
    pub path: Option<String>,
    pub subdomain: Option<String>,
    pub upstream: String,
    pub priority: Option<i64>,
}

#[derive(Serialize, Deserialize, FromRow, utoipa::ToSchema)]
pub struct ProjectRouteResponse {
    pub id: String,
    pub project_id: String,
    pub route_type: String,
    pub path: Option<String>,
    pub subdomain: Option<String>,
    pub upstream: String,
    pub priority: i64,
    pub created_at: i64,
}

#[utoipa::path(
    get,
    path = "/projects/{id}/routes",
    description = "List custom routes (path-based and alias) for a project.",
    params(
        ("id" = String, Path, description = "Project ID")
    ),
    responses(
        (status = 200, body = Vec<ProjectRouteResponse>),
        (status = 401),
        (status = 500),
    ),
    tag = "projects",
    security(("session_auth" = []))
)]
pub async fn list_routes(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<ProjectRouteResponse>>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("Authentication required"));
    }

    let routes: Vec<ProjectRouteResponse> = sqlx::query_as(
        "SELECT id, project_id, route_type, path, subdomain, upstream, priority, created_at FROM project_routes WHERE project_id = ? ORDER BY priority, created_at",
    )
    .bind(&project_id)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(routes))
}

#[utoipa::path(
    post,
    path = "/projects/{id}/routes",
    description = "Create a custom route (path-based or subdomain alias); rejects aliases that clash with project IDs.",
    params(
        ("id" = String, Path, description = "Project ID")
    ),
    request_body = CreateRouteRequest,
    responses(
        (status = 200, body = ProjectRouteResponse),
        (status = 400),
        (status = 409),
        (status = 401),
        (status = 500),
    ),
    tag = "projects",
    security(("session_auth" = []))
)]
pub async fn create_route(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateRouteRequest>,
) -> Result<Json<ProjectRouteResponse>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("Authentication required"));
    }

    let is_background: Option<bool> = sqlx::query_scalar("SELECT is_background FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| {
            tracing::error!(project_id = %project_id, error = %e, "create route: failed to read project");
            ApiError::from(e)
        })?;
    match is_background {
        None => return Err(ApiError::not_found("Project not found")),
        Some(true) => return Err(ApiError::bad_request("background projects cannot configure HTTP routes")),
        Some(false) => {}
    }

    if payload.route_type != "path" && payload.route_type != "alias" {
        return Err(ApiError::bad_request("route_type must be 'path' or 'alias'"));
    }

    if payload.route_type == "path" && payload.path.is_none() {
        return Err(ApiError::bad_request("path is required for path-based routes"));
    }

    if payload.route_type == "alias" && payload.subdomain.is_none() {
        return Err(ApiError::bad_request("subdomain is required for alias routes"));
    }

    // Reject alias values that conflict with existing project IDs or other aliases
    if payload.route_type == "alias" {
        let alias = payload.subdomain.as_deref().unwrap_or("");
        if !alias.is_empty() {
            // Check against project IDs
            let conflicts = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE id = ?")
                .bind(alias)
                .fetch_one(&state.db)
                .await
                .map_err(|e| {
                    tracing::error!(alias = %alias, error = %e, "create route: failed to check project ID conflict");
                    ApiError::from(e)
                })?;

            if conflicts > 0 {
                return Err(ApiError::conflict(format!("alias '{}' conflicts with an existing project ID", alias)));
            }

            // Check against existing aliases on other projects
            let existing: Option<String> = sqlx::query_scalar(
                "SELECT project_id FROM project_routes WHERE route_type = 'alias' AND subdomain = ? AND project_id != ? LIMIT 1",
            )
            .bind(alias)
            .bind(&project_id)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None);

            if let Some(other_pid) = existing {
                return Err(ApiError::conflict(format!(
                    "alias '{}' is already used by project '{}'",
                    alias, other_pid
                )));
            }
        }
    }

    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    let priority = payload.priority.unwrap_or(100);

    sqlx::query(
        "INSERT INTO project_routes (id, project_id, route_type, path, subdomain, upstream, priority, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&project_id)
    .bind(&payload.route_type)
    .bind(&payload.path)
    .bind(&payload.subdomain)
    .bind(&payload.upstream)
    .bind(priority)
    .bind(now)
    .execute(&state.db)
    .await?;

    // Trigger Caddy resync
    let _ = state.route_sync_tx.send(());

    Ok(Json(ProjectRouteResponse {
        id,
        project_id,
        route_type: payload.route_type,
        path: payload.path,
        subdomain: payload.subdomain,
        upstream: payload.upstream,
        priority,
        created_at: now,
    }))
}

#[utoipa::path(
    delete,
    path = "/projects/{id}/routes/{route_id}",
    description = "Delete a custom route and resync Caddy.",
    params(
        ("id" = String, Path, description = "Project ID"),
        ("route_id" = String, Path, description = "Route ID")
    ),
    responses(
        (status = 200),
        (status = 401),
        (status = 404),
        (status = 500),
    ),
    tag = "projects",
    security(("session_auth" = []))
)]
pub async fn delete_route(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Path((project_id, route_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("Authentication required"));
    }

    let result = sqlx::query("DELETE FROM project_routes WHERE id = ? AND project_id = ?")
        .bind(&route_id)
        .bind(&project_id)
        .execute(&state.db)
        .await?;

    if result.rows_affected() > 0 {
        // Trigger Caddy resync
        let _ = state.route_sync_tx.send(());
        Ok(Json(serde_json::json!({"deleted": true})))
    } else {
        Err(ApiError::not_found("Route not found"))
    }
}
