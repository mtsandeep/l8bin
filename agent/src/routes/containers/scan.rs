use axum::{Json, extract::State};
use litebin_common::agent_api::{
    ComposeFileResponse, ContainerEnvResponse, ContainerImportResult, ImportRequest, ImportResponse, UndoImportRequest,
    UndoImportResponse,
};
use litebin_common::error::ApiError;
use litebin_common::scan::ScanGroup;
use litebin_common::types::find_compose_file;

use crate::AgentState;

use super::env::projects_dir;

// ── Scan & Import Handlers ───────────────────────────────────────────────────

/// GET /containers/scan
/// Returns foreign (non-LiteBin-managed) container groups detected on this node.
pub async fn scan_containers(State(state): State<AgentState>) -> Result<Json<Vec<ScanGroup>>, ApiError> {
    let groups = state.docker.scan_foreign_containers().await.map_err(ApiError::from)?;
    Ok(Json(groups))
}

/// POST /containers/import
/// Performs the Docker-side structural import for a single project group:
/// renames containers, creates litebin network, connects all containers,
/// and writes compose.yaml + .env to disk.
pub async fn import_containers(
    State(state): State<AgentState>,
    Json(req): Json<ImportRequest>,
) -> Result<Json<ImportResponse>, ApiError> {
    // The project id becomes a directory under projects_dir() — reject
    // anything that could escape it before any Docker or filesystem work.
    // The orchestrator validates too; the agent must not trust its caller.
    if !litebin_common::validation::is_valid_project_id(&req.project_id) {
        return Err(ApiError::bad_request(format!(
            "invalid project id '{}': lowercase letters, digits and hyphens only (max 63 chars)",
            req.project_id
        )));
    }

    let mut results = Vec::new();
    let mut errors = Vec::new();

    for spec in &req.containers {
        let recreate = req.recreate.iter().any(|svc| svc == &spec.service_name);
        if recreate {
            continue;
        }
        let inspect = state
            .docker
            .inspect_container(&spec.container_id)
            .await
            .map_err(|e| ApiError::bad_request(format!("cannot inspect container before import: {e}")))?;
        let exposes_socket = inspect.mounts.as_ref().is_some_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.source.as_deref().is_some_and(litebin_common::docker::bind_source_exposes_docker_socket)
            })
        });
        if exposes_socket {
            return Err(ApiError::bad_request(
                "cannot import a container whose host mounts expose the Docker daemon socket",
            ));
        }
    }

    // Stop + remove the services marked for recreation (the orchestrator
    // creates their sanitized replacements right after). Everything else is
    // adopted live below.
    for svc in &req.recreate {
        let Some(spec) = req.containers.iter().find(|c| &c.service_name == svc) else { continue };
        if let Err(e) = state.docker.stop_container(&spec.container_id).await {
            tracing::warn!(service = %svc, error = %e, "import: stop before recreate failed (remove may still succeed)");
        }
        if let Err(e) = state.docker.remove_container(&spec.container_id).await {
            // A surviving original would run next to its sanitized
            // replacement — abort before any rename happens.
            return Err(ApiError::internal(format!(
                "cannot remove '{svc}' ({}) before recreation: {e} — the original container must not outlive its replacement",
                spec.container_id
            )));
        }
        tracing::info!(service = %svc, container_id = %spec.container_id, "import: removed for sanitized recreation");
    }

    // Rename each container (live — container keeps running)
    for spec in &req.containers {
        if req.recreate.iter().any(|svc| svc == &spec.service_name) {
            continue; // removed above; replaced by the orchestrator
        }
        match state.docker.rename_container(&spec.container_id, &spec.new_name).await {
            Ok(()) => {
                results.push(ContainerImportResult {
                    container_id: spec.container_id.clone(),
                    new_name: spec.new_name.clone(),
                    ok: true,
                    error: None,
                });
            }
            Err(e) => {
                tracing::error!(error = %e, container_id = %spec.container_id, "import: rename failed");
                results.push(ContainerImportResult {
                    container_id: spec.container_id.clone(),
                    new_name: spec.new_name.clone(),
                    ok: false,
                    error: Some(e.to_string()),
                });
                errors.push(format!("rename {} -> {}: {}", spec.container_id, spec.new_name, e));
            }
        }
    }

    // Create per-project litebin network (idempotent)
    if let Err(e) = state.docker.ensure_project_network(&req.project_id, None).await {
        tracing::error!(error = %e, project_id = %req.project_id, "import: failed to create project network");
        errors.push(format!("create network {}: {}", req.network_name, e));
    }

    // Connect each container to the new litebin network
    for spec in &req.containers {
        if req.recreate.iter().any(|svc| svc == &spec.service_name) {
            continue;
        }
        if let Err(e) = state.docker.connect_container_to_network(&spec.container_id, &req.network_name).await {
            tracing::warn!(error = %e, container = %spec.new_name, network = %req.network_name, "import: connect to network failed");
            errors.push(format!("connect {} to {}: {}", spec.new_name, req.network_name, e));
        }
    }

    // Connect the agent itself to the new network so it can proxy
    let agent_id = std::env::var("AGENT_CONTAINER_NAME").unwrap_or_else(|_| "litebin-agent".into());
    if let Err(e) = state.docker.connect_container_to_network(&agent_id, &req.network_name).await {
        tracing::debug!(error = %e, "import: agent connect to network skipped (likely already connected)");
    }

    // Write compose.yaml + .env to projects/{project_id}/
    let project_dir = projects_dir().join(&req.project_id);
    if let Err(e) = std::fs::create_dir_all(&project_dir) {
        errors.push(format!("create project dir: {e}"));
    } else {
        if let Some(ref compose_content) = req.compose_yaml {
            let compose_path = project_dir.join("compose.yaml");
            if let Err(e) = std::fs::write(&compose_path, compose_content) {
                errors.push(format!("write compose.yaml: {e}"));
            } else {
                tracing::info!(path = ?compose_path, "import: wrote compose.yaml");
            }
        }
        if let Some(ref env_content) = req.env_content {
            let env_path = project_dir.join(".env");
            if let Err(e) = std::fs::write(&env_path, env_content) {
                errors.push(format!("write .env: {e}"));
            } else {
                tracing::info!(path = ?env_path, "import: wrote .env");
            }
        }
        // Snapshot the written .env as applied — no pending env on a fresh import.
        crate::routes::containers::write_env_snapshot(&req.project_id);
    }

    Ok(Json(ImportResponse { results, errors }))
}

/// POST /containers/undo-import
/// Reverses a structural import: renames containers back to their pre-import
/// names, tears down the per-project network, and removes the copied project
/// directory. Adopted containers are never stopped — the only removals are
/// the sanitized replacements a failed recreate step created (`remove_names`).
/// Idempotent per piece — a missing container or network degrades to a warning.
pub async fn undo_import(
    State(state): State<AgentState>,
    Json(req): Json<UndoImportRequest>,
) -> Result<Json<UndoImportResponse>, ApiError> {
    // The undo deletes projects_dir().join(project_id) recursively — the id
    // must be a plain DNS label (rejects `..`, separators, …) and the
    // network removed must be the project's own managed one.
    if !litebin_common::validation::is_valid_project_id(&req.project_id) {
        return Err(ApiError::bad_request(format!(
            "invalid project id '{}': lowercase letters, digits and hyphens only (max 63 chars)",
            req.project_id
        )));
    }
    if req.network_name != litebin_common::types::project_network_name(&req.project_id, None) {
        return Err(ApiError::bad_request("network_name must be the project's managed network (litebin-{project_id})"));
    }

    let mut renamed = Vec::new();
    let mut warnings = Vec::new();

    for spec in &req.containers {
        // Only rename back containers that still carry the managed name — the
        // undo must be idempotent and must never touch a foreign name.
        let current = state
            .docker
            .inspect_container(&spec.container_id)
            .await
            .ok()
            .and_then(|info| info.name)
            .map(|name| name.trim_start_matches('/').to_string());
        match current.as_deref() {
            Some(name) if name == spec.managed_name => {
                match state.docker.rename_container(&spec.container_id, &spec.original_name).await {
                    Ok(()) => renamed.push(spec.original_name.clone()),
                    Err(e) => {
                        warnings.push(format!("rename {} back to {}: {}", spec.container_id, spec.original_name, e))
                    }
                }
            }
            Some(name) if name == spec.original_name => {
                tracing::debug!(container = %name, "undo-import: already back at its original name");
            }
            Some(name) => {
                warnings.push(format!(
                    "container {} is named '{name}', not the imported '{}'; left as-is",
                    spec.container_id, spec.managed_name
                ));
            }
            None => {
                warnings.push(format!("container {} no longer exists; nothing to rename", spec.container_id));
            }
        }
    }

    // Failed-import rollback: the sanitized replacements the recreate step
    // created are ours — stop and remove them (absent names are a no-op).
    for name in &req.remove_names {
        match state.docker.find_container_by_name(name).await {
            Ok(Some(cid)) => {
                let _ = state.docker.stop_container(&cid).await;
                if let Err(e) = state.docker.remove_container(&cid).await {
                    warnings.push(format!("remove replacement {name}: {e}"));
                }
            }
            Ok(None) => {}
            Err(e) => warnings.push(format!("lookup replacement {name}: {e}")),
        }
    }

    // The docker-observe sidecar network exists only after a sanitized
    // recreate (rollback path) — plain undos never created it.
    if !req.remove_names.is_empty() {
        let _ = state
            .docker
            .remove_named_network(&litebin_common::types::docker_observe_network_name(&req.project_id, None))
            .await;
    }

    // Disconnects every remaining endpoint (incl. this agent), then removes.
    if let Err(e) = state.docker.remove_named_network(&req.network_name).await {
        warnings.push(format!("remove network {}: {}", req.network_name, e));
    }

    // The import only ever wrote copies here; the original compose directory
    // of the adopted project was never touched.
    let project_dir = projects_dir().join(&req.project_id);
    if project_dir.exists()
        && let Err(e) = std::fs::remove_dir_all(&project_dir)
    {
        warnings.push(format!("remove project dir {}: {e}", project_dir.display()));
    }

    Ok(Json(UndoImportResponse { renamed, warnings }))
}

/// GET /containers/env?ids=a,b,c
/// Returns each container's env (`KEY=VALUE` from docker inspect). Used by the
/// orchestrator to bake runtime env into recreated services and reconstructed
/// single-container composes. Never exposed to the dashboard.
pub async fn container_env(
    State(state): State<AgentState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<ContainerEnvResponse>, ApiError> {
    let Some(ids) = params.get("ids") else {
        return Err(ApiError::bad_request("missing `ids` query param"));
    };
    let mut envs = Vec::new();
    for id in ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match state.docker.inspect_container(id).await {
            Ok(inspect) => {
                let env = inspect.config.as_ref().and_then(|c| c.env.clone()).unwrap_or_default();
                envs.push((id.to_string(), env));
            }
            // Best-effort: a container removed mid-import must not drop
            // the env capture for every other service on the node.
            Err(e) => {
                tracing::warn!(container_id = %id, error = %e, "container_env: container gone, skipping")
            }
        }
    }
    Ok(Json(ContainerEnvResponse { envs }))
}

/// GET /containers/compose-file?dir=<path>
/// Reads compose.yaml and .env from the given working directory on the host.
/// Used by the orchestrator during import (it can't read host paths from inside Docker).
pub async fn get_compose_file(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<ComposeFileResponse>, ApiError> {
    let dir = match params.get("dir") {
        Some(d) => std::path::PathBuf::from(d),
        None => return Err(ApiError::bad_request("missing `dir` query param")),
    };

    // Validate: must be an absolute path pointing to an existing directory
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(ApiError::bad_request("dir must be an absolute path to an existing directory"));
    }

    // Canonicalize to resolve symlinks and .. components
    let dir = dir.canonicalize().map_err(|_| ApiError::not_found("directory does not exist"))?;

    let compose_yaml: Option<String> =
        find_compose_file(&dir).and_then(|name| std::fs::read_to_string(dir.join(name)).ok());

    let env_content: Option<String> = std::fs::read_to_string(dir.join(".env")).ok();

    Ok(Json(ComposeFileResponse { compose_yaml, env_content }))
}
