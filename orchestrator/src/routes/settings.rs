use axum::{
    Json,
    extract::{Path, State},
};
use axum_login::AuthSession;
use serde::Deserialize;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::db::models::Project;
use litebin_common::error::ApiError;
use litebin_common::types::DeployType;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateSettingsRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub custom_domain: Option<String>,
    pub auto_stop_enabled: Option<bool>,
    pub auto_stop_timeout_mins: Option<i64>,
    pub auto_start_enabled: Option<bool>,
    pub allow_raw_ports: Option<bool>,
    pub cmd: Option<String>,
    pub memory_limit_mb: Option<i64>,
    pub cpu_limit: Option<f64>,
    pub port: Option<i64>,
}

#[utoipa::path(
    patch,
    path = "/projects/{id}/settings",
    description = "Update project settings (name, custom domain, auto-stop/start, resource limits, app port); only provided fields change.",
    params(
        ("id" = String, Path, description = "Project ID")
    ),
    request_body = UpdateSettingsRequest,
    responses(
        (status = 200, body = crate::db::models::Project),
        (status = 400),
        (status = 404),
        (status = 409),
        (status = 500),
    ),
    tag = "settings",
    security(("session_auth" = []))
)]
pub async fn update_project_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<UpdateSettingsRequest>,
) -> Result<Json<Project>, ApiError> {
    // Validate auto_stop_timeout_mins >= 1
    if let Some(mins) = payload.auto_stop_timeout_mins
        && mins < 1
    {
        return Err(ApiError::bad_request("auto_stop_timeout_mins must be at least 1".to_string()));
    }

    // Normalize and validate custom_domain if provided
    // Empty string → clear (set to NULL); non-empty → validate format & uniqueness
    let resolved_domain: Option<Option<String>> = if let Some(ref d) = payload.custom_domain {
        let trimmed = d.trim().to_lowercase();
        if trimmed.is_empty() {
            // Empty string means "clear the domain"
            Some(None)
        } else {
            let trimmed = crate::validation::validate_custom_domain(&trimmed).map_err(ApiError::bad_request)?;
            // Uniqueness check
            let conflict: Option<String> =
                sqlx::query_scalar("SELECT id FROM projects WHERE custom_domain = ? AND id != ?")
                    .bind(&trimmed)
                    .bind(&id)
                    .fetch_optional(&state.db)
                    .await?
                    .flatten();

            if let Some(conflict_id) = conflict {
                return Err(ApiError::conflict(format!("domain already in use by project '{}'", conflict_id)));
            }
            Some(Some(trimmed))
        }
    } else {
        None // not provided in request
    };

    // Check project exists
    let existing =
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?").bind(&id).fetch_optional(&state.db).await?;

    let Some(existing) = existing else {
        return Err(ApiError::not_found(format!("project '{}' not found", id)));
    };
    if existing.is_background && (payload.auto_stop_enabled == Some(true) || payload.auto_start_enabled == Some(true)) {
        return Err(ApiError::bad_request(
            "background projects cannot enable auto-stop or request-driven auto-start".to_string(),
        ));
    }
    if existing.is_background && matches!(resolved_domain, Some(Some(_))) {
        return Err(ApiError::bad_request("background projects cannot configure a custom domain".to_string()));
    }
    // Port applies to single-service web projects only — compose ports come from the compose file.
    if let Some(port) = payload.port {
        if !(1..=65535).contains(&port) {
            return Err(ApiError::bad_request("port must be between 1 and 65535".to_string()));
        }
        if existing.is_background {
            return Err(ApiError::bad_request("background projects have no HTTP port".to_string()));
        }
        if existing.deploy_type == Some(DeployType::Compose) {
            return Err(ApiError::bad_request(
                "compose projects manage ports via compose.yaml — redeploy with an updated file".to_string(),
            ));
        }
    }
    let old_domain = existing.custom_domain.clone();
    let domain_changed = resolved_domain.as_ref().is_some_and(|domain| *domain != old_domain);
    let new_port = payload.port.filter(|port| Some(*port) != existing.internal_port);

    if payload.name.is_none()
        && payload.description.is_none()
        && resolved_domain.is_none()
        && payload.auto_stop_enabled.is_none()
        && payload.auto_stop_timeout_mins.is_none()
        && payload.auto_start_enabled.is_none()
        && payload.allow_raw_ports.is_none()
        && payload.cmd.is_none()
        && payload.memory_limit_mb.is_none()
        && payload.cpu_limit.is_none()
        && payload.port.is_none()
    {
        return Ok(Json(existing));
    }

    // Build dynamic UPDATE — only set fields present in the request
    let mut update = sqlx::QueryBuilder::new("UPDATE projects SET updated_at = ");
    update.push_bind(chrono::Utc::now().timestamp());
    if let Some(name) = payload.name.as_deref() {
        let name = (!name.trim().is_empty()).then(|| name.to_string());
        update.push(", name = ").push_bind(name);
    }
    if let Some(description) = payload.description.as_deref() {
        let description = (!description.trim().is_empty()).then(|| description.to_string());
        update.push(", description = ").push_bind(description);
    }
    if let Some(domain) = resolved_domain {
        update.push(", custom_domain = ").push_bind(domain);
    }
    if let Some(enabled) = payload.auto_stop_enabled {
        update.push(", auto_stop_enabled = ").push_bind(enabled);
    }
    if let Some(mins) = payload.auto_stop_timeout_mins {
        update.push(", auto_stop_timeout_mins = ").push_bind(mins);
    }
    if let Some(enabled) = payload.auto_start_enabled {
        update.push(", auto_start_enabled = ").push_bind(enabled);
    }
    if let Some(allowed) = payload.allow_raw_ports {
        update.push(", allow_raw_ports = ").push_bind(allowed);
    }
    if let Some(cmd) = payload.cmd.as_deref() {
        let cmd = (!cmd.is_empty()).then_some(cmd);
        update.push(", cmd = ").push_bind(cmd);
    }
    if let Some(mb) = payload.memory_limit_mb {
        update.push(", memory_limit_mb = ").push_bind(mb);
    }
    if let Some(limit) = payload.cpu_limit {
        update.push(", cpu_limit = ").push_bind(limit);
    }
    if let Some(port) = payload.port {
        update.push(", internal_port = ").push_bind(port);
    }
    update.push(" WHERE id = ").push_bind(&id).build().execute(&state.db).await?;

    // Keep capability grants in sync with legacy boolean settings.
    if let Some(true) = payload.allow_raw_ports {
        crate::capabilities::grant(&state.db, &id, litebin_common::capabilities::ProjectCapability::RawPorts, None)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    } else if let Some(false) = payload.allow_raw_ports {
        crate::capabilities::revoke(&state.db, &id, litebin_common::capabilities::ProjectCapability::RawPorts)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    // Propagate project-level resource limit edits to every service in project_services,
    // marking them as overridden so compose redeploys preserve the dashboard setting.
    if payload.memory_limit_mb.is_some() || payload.cpu_limit.is_some() {
        let mut services = sqlx::QueryBuilder::new("UPDATE project_services SET limits_overridden = 1");
        if let Some(mb) = payload.memory_limit_mb {
            services.push(", memory_limit_mb = ").push_bind(mb);
        }
        if let Some(limit) = payload.cpu_limit {
            services.push(", cpu_limit = ").push_bind(limit);
        }
        let _ = services.push(" WHERE project_id = ").push_bind(&id).build().execute(&state.db).await;
    }

    // Route resolution prefers the public service row's port over projects.internal_port — update both + resync.
    if let Some(port) = new_port {
        if let Err(e) = sqlx::query("UPDATE project_services SET port = ? WHERE project_id = ? AND is_public = 1")
            .bind(port)
            .bind(&id)
            .execute(&state.db)
            .await
        {
            tracing::warn!(project_id = %id, error = %e, "settings: failed to update public service port");
        }
        crate::routes::manage::sync_caddy(&state).await;
    }
    // Resync Caddy if custom_domain changed
    else if domain_changed {
        crate::routes::manage::sync_caddy(&state).await;
    }

    // Fetch and return the updated project
    let updated =
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?").bind(&id).fetch_one(&state.db).await?;

    // Push project meta to agent if lifecycle or raw-port settings changed.
    if (payload.auto_start_enabled.is_some() || payload.allow_raw_ports.is_some())
        && let Some(ref node_id) = updated.node_id
        && node_id != "local"
    {
        crate::cloudflare_router::push_project_meta_to_agent(node_id, &state.db, &state.node_clients, &state.config)
            .await;
    }

    Ok(Json(updated))
}

// ── Per-Service Settings ──────────────────────────────────────────────────

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateServiceSettingsRequest {
    pub memory_limit_mb: Option<Option<i64>>,
    pub cpu_limit: Option<Option<f64>>,
}

#[utoipa::path(
    patch,
    path = "/projects/{id}/services/{name}/settings",
    description = "Update per-service resource limits (memory, CPU) for a compose service.",
    params(
        ("id" = String, Path, description = "Project ID"),
        ("name" = String, Path, description = "Service name")
    ),
    request_body = UpdateServiceSettingsRequest,
    responses(
        (status = 200),
        (status = 401),
        (status = 404),
        (status = 500),
    ),
    tag = "settings",
    security(("session_auth" = []))
)]
pub async fn update_service_settings(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Path((project_id, service_name)): Path<(String, String)>,
    Json(payload): Json<UpdateServiceSettingsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("Authentication required"));
    }

    // Verify project exists
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?;

    if project.is_none() {
        return Err(ApiError::not_found(format!("project '{}' not found", project_id)));
    }

    // Verify service exists in project_services
    let existing: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM project_services WHERE project_id = ? AND service_name = ? LIMIT 1")
            .bind(&project_id)
            .bind(&service_name)
            .fetch_optional(&state.db)
            .await?;

    if existing.is_none() {
        return Err(ApiError::not_found(format!("service '{}' not found in project '{}'", service_name, project_id)));
    }

    if payload.memory_limit_mb.is_none() && payload.cpu_limit.is_none() {
        return Ok(Json(serde_json::json!({"updated": true})));
    }

    let mut update = sqlx::QueryBuilder::new("UPDATE project_services SET ");
    let mut set = update.separated(", ");
    if let Some(memory_limit_mb) = payload.memory_limit_mb {
        set.push("memory_limit_mb = ").push_bind_unseparated(memory_limit_mb);
    }
    if let Some(cpu_limit) = payload.cpu_limit {
        set.push("cpu_limit = ").push_bind_unseparated(cpu_limit);
    }
    set.push("limits_overridden = 1");

    update
        .push(" WHERE project_id = ")
        .push_bind(&project_id)
        .push(" AND service_name = ")
        .push_bind(&service_name)
        .build()
        .execute(&state.db)
        .await?;

    let now = chrono::Utc::now().timestamp();
    // Update project's updated_at timestamp too
    if let Err(e) = sqlx::query("UPDATE projects SET updated_at = ? WHERE id = ?")
        .bind(now)
        .bind(&project_id)
        .execute(&state.db)
        .await
    {
        tracing::warn!(project_id = %project_id, error = %e, "settings: failed to update project timestamp");
    }

    Ok(Json(serde_json::json!({"updated": true})))
}
