use axum::{
    Json,
    body::Body,
    extract::{Query, State},
};
use litebin_common::agent_api::{
    InspectQueryParams, InspectResponse, LoadImageQueryParams, LoadImageResponse, PruneResponse, RemoveImageRequest,
    RemoveImageResponse,
};
use litebin_common::error::ApiError;

use crate::AgentState;

/// POST /images/load
/// Accepts a raw tar body (docker save output) and loads it into Docker.
/// Streams the body directly to Docker without buffering.
pub async fn load_image(
    State(state): State<AgentState>,
    Query(params): Query<LoadImageQueryParams>,
    body: Body,
) -> Result<Json<LoadImageResponse>, ApiError> {
    let byte_stream = body.into_data_stream();

    let loaded = state.docker.load_image(byte_stream).await.map_err(ApiError::from)?;
    // Record the reference the daemon actually loaded — OCI tars may
    // load under the config digest while the project records the manifest digest.
    let resolved_id = match state.docker.inspect_image_id(&params.image_id).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, image_id = %params.image_id, loaded = ?loaded, "image ref unresolvable; using loaded ref");
            loaded.first().cloned().unwrap_or_else(|| params.image_id.clone())
        }
    };
    Ok(Json(LoadImageResponse { image_id: resolved_id }))
}

/// POST /images/remove-unused
/// Removes an image if it's not actively used by any container.
pub async fn remove_unused_image(
    State(state): State<AgentState>,
    Json(req): Json<RemoveImageRequest>,
) -> Result<Json<RemoveImageResponse>, ApiError> {
    let removed = state.docker.remove_unused_image(&req.image).await.map_err(ApiError::from)?;
    Ok(Json(RemoveImageResponse { removed }))
}

/// GET /images/inspect
/// Resolves an image reference (tag, digest, or ID) to its sha256 image ID.
pub async fn inspect_image(
    State(state): State<AgentState>,
    Query(params): Query<InspectQueryParams>,
) -> Result<Json<InspectResponse>, ApiError> {
    let image_id = state.docker.inspect_image_id(&params.image).await.map_err(|e| {
        tracing::debug!(error = %e, image = %params.image, "image inspect failed");
        ApiError::not_found(format!("image not found: {e}"))
    })?;
    Ok(Json(InspectResponse { image_id }))
}

/// POST /images/prune
/// Prunes all dangling (unused) images and returns bytes reclaimed.
pub async fn prune_images(State(state): State<AgentState>) -> Result<Json<PruneResponse>, ApiError> {
    let bytes_reclaimed = state.docker.prune_dangling_images().await.map_err(ApiError::from)?;
    Ok(Json(PruneResponse { bytes_reclaimed }))
}
