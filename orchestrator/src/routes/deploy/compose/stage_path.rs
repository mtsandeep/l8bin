use axum::Json;
use serde_json::json;

use crate::AppState;
use crate::nodes;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::{ApiError, error_message};
use litebin_common::types::ProjectStatus;

use super::form::ComposeForm;
use super::persist::PersistedCompose;
use super::validate::{ValidatedCompose, strip_summary};

/// First-deploy staging: prepare compose + runtime .env (via remote agent
/// batch-run with `stage_only` when not local), do not start containers.
pub(super) async fn stage_only_path(
    state: &AppState,
    form: &ComposeForm,
    v: &ValidatedCompose,
    p: &PersistedCompose,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project_id = &form.project_id;
    let target_node_id = &p.target_node_id;

    if target_node_id != "local" {
        let agent = match nodes::client::AgentClient::resolve(state, target_node_id).await {
            Ok(a) => a,
            Err(e) => {
                if let Err(e) = status::transition(
                    &state.db,
                    project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await
                {
                    tracing::warn!(project_id = %project_id, error = %e, "compose stage: failed to transition to Error");
                }
                return Err(ApiError::service_unavailable(format!("node client unavailable: {e}")));
            }
        };

        let payload = match crate::routes::manage::multi_service::build_batch_run_payload(
            &state.db,
            crate::routes::manage::multi_service::BatchRunInputs {
                project_id: project_id.clone(),
                compose_yaml: v.compose_yaml.clone(),
                service_order: v.start_order.clone(),
                target_services: None,
                allow_raw_ports: None,
                docker_observe: Some(p.docker_observe),
                host_network: Some(p.host_network),
                is_background: v.is_background,
                force_pull: form.force_pull,
                stage_only: true,
                node_id: None,
            },
        )
        .await
        {
            Ok(payload) => payload,
            Err(e) => {
                if let Err(e) = status::transition(
                    &state.db,
                    project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await
                {
                    tracing::warn!(project_id = %project_id, error = %e, "compose stage: failed to transition to Error");
                }
                return Err(ApiError::service_unavailable(e.to_string()));
            }
        };
        if let Err(e) = agent.batch_run(&payload).await {
            if let nodes::client::AgentClientError::Status { body, .. } = &e {
                tracing::error!(body = %body, "remote compose stage failed");
                if let Err(transition_error) = status::transition(
                    &state.db,
                    project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await
                {
                    tracing::warn!(project_id = %project_id, error = %transition_error, "compose stage: failed to transition to Error");
                }
                return Err(ApiError::service_unavailable(format!("remote stage failed: {}", error_message(body))));
            }
            tracing::error!(error = %e, "remote compose stage request failed");
            if let Err(transition_error) =
                status::transition(&state.db, project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None)
                    .await
            {
                tracing::warn!(project_id = %project_id, error = %transition_error, "compose stage: failed to transition to Error");
            }
            return Err(e.into());
        }
    }

    if let Err(e) =
        status::transition(&state.db, project_id, ProjectStatus::Unconfigured, &ProjectUpdateFields::default(), None)
            .await
    {
        tracing::error!(project_id = %project_id, error = %e, "compose stage: failed to mark project unconfigured");
        return Err(ApiError::internal("failed to persist staged deployment status"));
    }

    tracing::info!(
        project_id = %project_id,
        node_id = %target_node_id,
        "compose deployment staged; awaiting runtime configuration"
    );

    let deferred_ids: Vec<&str> = v.deferred_capabilities.iter().map(|c| c.id()).collect();
    let mut warnings: Vec<String> = if deferred_ids.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "Capabilities deferred: {}. The project cannot start until they are granted in Settings → Capabilities.",
            deferred_ids.join(", ")
        )]
    };
    if !v.stripped_ports.is_empty() {
        warnings.push(format!("Host port bindings removed (container-only): {}.", strip_summary(&v.stripped_ports)));
    }
    let message = if deferred_ids.is_empty() {
        "Deployment staged. Configure runtime secrets, then start the project.".to_string()
    } else {
        "Deployment staged. Grant the required capabilities (Settings → Capabilities), configure runtime secrets, then start the project.".to_string()
    };

    Ok(Json(json!({
        "status": "unconfigured",
        "project_id": project_id,
        "node_id": target_node_id,
        "url": if v.is_background { serde_json::Value::Null } else { json!(crate::routes::deploy::resolved_project_url(project_id, p.project.custom_domain.as_deref(), &state.platform.domain())) },
        "custom_domain": p.project.custom_domain,
        "deferred_capabilities": deferred_ids,
        "warnings": warnings,
        "message": message,
    })))
}
