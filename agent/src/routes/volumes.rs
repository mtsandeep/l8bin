//! Transfer endpoints for project migration: stream volumes, project
//! directories, and images as tars between nodes.

use axum::{
    Json,
    body::Body,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use litebin_common::agent_api::TransferRequest;
use litebin_common::docker::TransferKind;
use litebin_common::error::ApiError;

use crate::AgentState;

/// Relative binds (`projects/…`) must be mounted by HOST path — resolve against
/// this node's host projects dir. Other names pass through.
fn resolve_mount(state: &AgentState, name: &str) -> String {
    match name.strip_prefix("projects/") {
        Some(rest) => match state.docker.projects_host_dir() {
            Some(host) => format!("{host}/{rest}"),
            None => name.to_string(),
        },
        None => name.to_string(),
    }
}

/// POST /volumes/export?kind=&name=
pub async fn export_volume(
    State(state): State<AgentState>,
    Query(req): Query<TransferRequest>,
) -> Result<Response, ApiError> {
    let Some(kind) = TransferKind::parse(&req.kind, &req.name) else {
        return Err(ApiError::bad_request(format!("unknown transfer kind '{}'", req.kind)));
    };
    if matches!(kind, TransferKind::Image(_)) {
        return Err(ApiError::bad_request("image transfers use /images/export"));
    }
    let kind = match kind {
        TransferKind::Volume(v) => TransferKind::Volume(resolve_mount(&state, &v)),
        other => other,
    };
    let stream = state
        .docker
        .transfer_export(&kind, state.docker.projects_host_dir())
        .await
        .map_err(|e| ApiError::internal(format!("export failed: {e}")))?;
    let body = Body::from_stream(stream);
    Ok((StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/x-tar")], body).into_response())
}

/// POST /volumes/import?kind=&name=  (body: tar stream)
pub async fn import_volume(
    State(state): State<AgentState>,
    Query(req): Query<TransferRequest>,
    body: Body,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Some(kind) = TransferKind::parse(&req.kind, &req.name) else {
        return Err(ApiError::bad_request(format!("unknown transfer kind '{}'", req.kind)));
    };
    if matches!(kind, TransferKind::Image(_)) {
        return Err(ApiError::bad_request("image transfers use /images/load"));
    }
    let kind = match kind {
        TransferKind::Volume(v) => TransferKind::Volume(resolve_mount(&state, &v)),
        other => other,
    };
    let tar = body.into_data_stream().map(strip_body_error);
    state
        .docker
        .transfer_import(&kind, state.docker.projects_host_dir(), tar)
        .await
        .map_err(|e| ApiError::internal(format!("import failed: {e}")))?;
    Ok(Json(serde_json::json!({"imported": req.name})))
}

/// POST /images/export?name=  (docker-save tar stream)
pub async fn export_image(
    State(state): State<AgentState>,
    Query(req): Query<TransferRequest>,
) -> Result<Response, ApiError> {
    let kind = TransferKind::Image(req.name.clone());
    let stream = state
        .docker
        .transfer_export(&kind, state.docker.projects_host_dir())
        .await
        .map_err(|e| ApiError::internal(format!("export failed: {e}")))?;
    let body = Body::from_stream(stream);
    Ok((StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/x-tar")], body).into_response())
}

/// GET /containers/anonymous-volumes?container_id={id}
#[derive(serde::Deserialize)]
pub struct AnonymousVolumesQuery {
    pub container_id: String,
}

pub async fn anonymous_volumes(
    State(state): State<AgentState>,
    Query(q): Query<AnonymousVolumesQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let volumes = state
        .docker
        .anonymous_volume_names(&q.container_id)
        .await
        .map_err(|e| ApiError::internal(format!("inspect failed: {e}")))?;
    Ok(Json(serde_json::json!({ "volumes": volumes })))
}

/// POST /volumes/remove — delete one named Docker volume (already gone is a success).
pub async fn remove_volume(
    State(state): State<AgentState>,
    Json(req): Json<litebin_common::agent_api::RemoveVolumeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use litebin_common::types::VolumeKind;
    if litebin_common::types::classify_volume(&req.volume) != VolumeKind::DockerVolume {
        return Err(ApiError::bad_request("not a named volume"));
    }
    state.docker.remove_volume(&req.volume).await.map_err(|e| ApiError::internal(format!("remove failed: {e}")))?;
    Ok(Json(serde_json::json!({ "removed": req.volume })))
}

/// GET /volumes/usage?name={volume|projects/…}
#[derive(serde::Deserialize)]
pub struct VolumeUsageQuery {
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
}

pub async fn volume_usage(
    State(state): State<AgentState>,
    Query(req): Query<VolumeUsageQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if req.name.starts_with('/') || req.name.split('/').any(|c| c == "..") {
        return Err(ApiError::bad_request("invalid path"));
    }
    let mount = resolve_mount(&state, &req.name);
    let bytes =
        state.docker.volume_usage_bytes(&mount).await.map_err(|e| ApiError::internal(format!("usage failed: {e}")))?;
    state.volume_usage_cache.insert(req.name, (bytes, std::time::Instant::now()));
    Ok(Json(serde_json::json!({ "bytes": bytes })))
}

/// POST /volumes/batch-usage — return cached `du` sizes immediately and refresh stale/missing in background.
pub async fn batch_volume_usage(
    State(state): State<AgentState>,
    Json(req): Json<litebin_common::agent_api::BatchVolumeUsageRequest>,
) -> impl IntoResponse {
    const TTL_SECS: u64 = 600;
    let mut sizes = std::collections::HashMap::with_capacity(req.volumes.len());
    let mut to_refresh = Vec::new();

    for name in req.volumes {
        if name.starts_with('/') || name.split('/').any(|c| c == "..") {
            continue;
        }
        if let Some(entry) = state.volume_usage_cache.get(&name) {
            sizes.insert(name.clone(), entry.0);
            if entry.1.elapsed().as_secs() >= TTL_SECS {
                to_refresh.push(name);
            }
        } else {
            to_refresh.push(name);
        }
    }

    if !to_refresh.is_empty()
        && state
            .volume_du_refreshing
            .compare_exchange(false, true, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire)
            .is_ok()
    {
        let bg_state = state.clone();
        tokio::spawn(async move {
            struct ResetFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for ResetFlag {
                fn drop(&mut self) {
                    self.0.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let _reset = ResetFlag(bg_state.volume_du_refreshing.clone());
            let pause = litebin_common::docker::du_probe_pause();
            let mut ran_any = false;
            for name in to_refresh {
                if ran_any {
                    tokio::time::sleep(pause).await;
                }
                ran_any = true;
                let mount = resolve_mount(&bg_state, &name);
                let bytes = match bg_state.docker.volume_usage_bytes(&mount).await {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(volume = %mount, error = %e, "agent: volume_usage_bytes failed");
                        0
                    }
                };
                bg_state.volume_usage_cache.insert(name, (bytes, std::time::Instant::now()));
            }
        });
    }

    (StatusCode::OK, Json(litebin_common::agent_api::BatchVolumeUsageResponse { sizes })).into_response()
}

/// Body chunks are infallible for the import consumer — a client disconnect
/// mid-upload surfaces as a truncated tar that Docker's extraction rejects.
fn strip_body_error(chunk: Result<axum::body::Bytes, axum::Error>) -> axum::body::Bytes {
    chunk.unwrap_or_default()
}
