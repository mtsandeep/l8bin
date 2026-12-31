mod form;
mod local;
mod persist;
pub(crate) mod preflight;
mod remote;
mod stage_path;
mod validate;

use axum::extract::Multipart;
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use axum_login::AuthSession;
use litebin_common::error::ApiError;
use serde_json::json;

use crate::AppState;
use crate::auth::backend::PasswordBackend;

use form::ComposeForm;
use persist::persist_compose_deploy;
use stage_path::stage_only_path;
use validate::{strip_summary, validate_compose_request};

#[utoipa::path(
    post,
    path = "/deploy/compose",
    request_body(content = String, description = "Multipart form with project_id and compose file"),
    description = "Deploy a multi-service project from a docker-compose file (multipart form: project_id, optional name/description/node_id/auto-stop/auto-start/is_background/custom_domain fields, and the compose file).",
    responses(
        (status = 200, description = "Compose deployment started"),
        (status = 400, description = "Missing project_id"),
        (status = 401, description = "Authentication required"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn deploy_compose(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    // Parse multipart fields
    let mut project_id = None;
    let mut name = None;
    let mut description = None;
    let mut node_id = None;
    let mut auto_stop_enabled = None;
    let mut auto_stop_timeout_mins = None;
    let mut auto_start_enabled = None;
    let mut is_background = None;
    let mut custom_domain = None;
    let mut allow_raw_ports = None;
    let mut grant_capabilities_raw = None;
    let mut defer_capabilities_raw = None;
    let mut strip_host_ports = false;
    let mut compose_content = None;
    let mut target_services_raw = None;
    let mut stage_only_requested = false;
    let mut memory_limit_mb = None;
    let mut cpu_limit = None;
    let mut env_raw = None;
    let mut force_pull = false;

    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = match field.name() {
            Some(n) => n.to_string(),
            None => continue,
        };

        match field_name.as_str() {
            "project_id" => {
                project_id = field.text().await.ok();
            }
            "name" => {
                name = field.text().await.ok();
            }
            "description" => {
                description = field.text().await.ok();
            }
            "node_id" => {
                node_id = field.text().await.ok();
            }
            "auto_stop_enabled" => {
                auto_stop_enabled = field.text().await.ok().and_then(|v| v.parse::<bool>().ok());
            }
            "auto_stop_timeout_mins" => {
                auto_stop_timeout_mins = field.text().await.ok().and_then(|v| v.parse::<i64>().ok());
            }
            "auto_start_enabled" => {
                auto_start_enabled = field.text().await.ok().and_then(|v| v.parse::<bool>().ok());
            }
            "is_background" => {
                is_background = field.text().await.ok().and_then(|v| v.parse::<bool>().ok());
            }
            "custom_domain" => {
                custom_domain = field.text().await.ok();
            }
            "allow_raw_ports" => {
                allow_raw_ports = field.text().await.ok().and_then(|v| v.parse::<bool>().ok());
            }
            "grant_capabilities" => {
                grant_capabilities_raw = field.text().await.ok();
            }
            "defer_capabilities" => {
                defer_capabilities_raw = field.text().await.ok();
            }
            "strip_host_ports" => {
                strip_host_ports = field.text().await.ok().and_then(|v| v.parse::<bool>().ok()).unwrap_or(false);
            }
            "compose" => {
                compose_content = field.bytes().await.ok();
            }
            "target_services" => {
                target_services_raw = field.text().await.ok();
            }
            "stage_only" => {
                stage_only_requested = field.text().await.ok().and_then(|v| v.parse::<bool>().ok()).unwrap_or(false);
            }
            "memory_limit_mb" => {
                memory_limit_mb = field.text().await.ok().and_then(|v| v.parse::<i64>().ok());
            }
            "cpu_limit" => {
                cpu_limit = field.text().await.ok().and_then(|v| v.parse::<f64>().ok());
            }
            "env" => {
                env_raw = field.text().await.ok();
            }
            "force_pull" => {
                force_pull = field.text().await.ok().and_then(|v| v.parse::<bool>().ok()).unwrap_or(false);
            }
            _ => {
                tracing::debug!(field = %field_name, "ignoring unknown multipart field");
            }
        }
    }

    let project_id = match project_id {
        Some(id) if !id.is_empty() => id,
        _ => return Err(ApiError::bad_request("project_id is required")),
    };

    let compose_bytes = match compose_content {
        Some(b) if !b.is_empty() => b,
        _ => return Err(ApiError::bad_request("compose file is required")),
    };

    let compose_yaml = String::from_utf8(compose_bytes.to_vec())
        .map_err(|e| ApiError::bad_request(format!("compose file is not valid UTF-8: {e}")))?;

    // Authenticate
    let user_id = match auth_session.user().await {
        Some(u) => u.id.clone(),
        None => match crate::auth::extract_deploy_token(&state, &headers, &project_id).await {
            Some(uid) => uid,
            None => {
                return Err(ApiError::unauthorized(
                    "Authentication required. Use session login or provide a deploy token.",
                ));
            }
        },
    };

    let env = match env_raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let map: std::collections::BTreeMap<String, String> =
                serde_json::from_str(raw).map_err(|e| ApiError::bad_request(format!("invalid env JSON: {e}")))?;
            crate::routes::env::validate_env_map(&map)?;
            Some(map)
        }
        None => None,
    };

    let form = ComposeForm {
        project_id,
        name,
        description,
        node_id,
        auto_stop_enabled,
        auto_stop_timeout_mins,
        auto_start_enabled,
        is_background,
        custom_domain,
        allow_raw_ports,
        grant_capabilities_raw,
        defer_capabilities_raw,
        strip_host_ports,
        compose_yaml,
        target_services_raw,
        stage_only_requested,
        memory_limit_mb,
        cpu_limit,
        env,
        force_pull,
    };

    let mut v = match validate_compose_request(&state, &form).await {
        Ok(v) => v,
        Err(validate::ValidationRejection::Error(e)) => return Err(e),
        Err(validate::ValidationRejection::Detailed(resp)) => return Ok(resp),
    };

    let now = chrono::Utc::now().timestamp();

    let p = persist_compose_deploy(&state, &user_id, &form, &mut v, now).await?;
    crate::https::prepare(&state, &form.project_id, None).await;

    // First-deploy staging: prepare compose + runtime .env, do not start containers.
    if v.stage_only {
        return stage_only_path(&state, &form, &v, &p).await.map(IntoResponse::into_response);
    }

    // Local vs remote deploy path
    if p.target_node_id != "local" {
        return remote::remote_deploy_path(&state, &form, &v, &p, now).await;
    }

    // --- Local path: spawn background task for heavy lifting ---
    let state_clone = state.clone();
    let project_id_clone = form.project_id.clone();
    let project_clone = p.project.clone();
    let compose_clone = v.compose.clone();
    let start_order_clone = v.start_order.clone();
    let target_node_id_clone = p.target_node_id.clone();
    let target_services_clone = v.target_services.clone();
    let old_service_digests_clone = p.old_service_digests.clone();
    let existing_node_id_clone = p.existing_node_id.clone();
    let was_stopped_clone = p.was_stopped;
    let force_pull_clone = form.force_pull;
    let docker_observe = p.docker_observe;
    let project_custom_domain = p.project.custom_domain.clone();
    let permit = p.permit;

    tokio::spawn(async move {
        let _permit = permit;
        crate::routes::deploy::logs::push_deploy_log(&state_clone, &project_id_clone, "Compose deployment started");

        let result: Result<(), anyhow::Error> = local::run_local_compose_deploy(
            state_clone.clone(),
            project_id_clone.clone(),
            project_clone,
            compose_clone,
            start_order_clone,
            target_node_id_clone,
            target_services_clone.clone(),
            old_service_digests_clone,
            existing_node_id_clone,
            was_stopped_clone,
            force_pull_clone,
        )
        .await;

        if let Err(e) = result {
            tracing::error!(project_id = %project_id_clone, error = %e, "background compose deploy failed");
            crate::routes::deploy::logs::push_deploy_log(
                &state_clone,
                &project_id_clone,
                &format!("Deploy failed: {}", e),
            );
            local::persist_background_failure(&state_clone, &project_id_clone, target_services_clone.as_ref()).await;
        }
    });

    // Explain the fail-closed translation when observation was not granted.
    let mut sock_warnings: Vec<String> = if !docker_observe && form.compose_yaml.contains("/docker.sock") {
        vec!["Docker socket declaration found without docker-observe — the raw socket was removed".into()]
    } else {
        vec![]
    };
    if !v.stripped_ports.is_empty() {
        sock_warnings
            .push(format!("Host port bindings removed (container-only): {}.", strip_summary(&v.stripped_ports)));
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "status": "deploying",
            "project_id": form.project_id,
            "url": if v.is_background { serde_json::Value::Null } else { json!(crate::routes::deploy::resolved_project_url(&form.project_id, project_custom_domain.as_deref(), &state.platform.domain())) },
            "custom_domain": project_custom_domain,
            "message": "Compose deployment started in background",
            "warnings": sock_warnings,
        })),
    )
        .into_response())
}
