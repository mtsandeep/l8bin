//! Direct-upload endpoint for the agent (used when the client uploads straight
//! to the agent node rather than relaying through the master).
//!
//! `mint_upload_token` lives on the **main mTLS router** (called by the master).
//! `status` / `chunk` / `commit` (and their per-artifact `blob/{digest}/…` variants)
//! live on a **loopback/Docker-network-only** server reached by the agent's Caddy
//! on `:443` via the `/__l8b_upload/*` reverse-proxy route. The token gates access;
//! the management mTLS port is not involved.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
};
use litebin_common::error::ApiError;
use litebin_common::upload::{
    self, DEFAULT_TTL_SECS, MintRequest, MintResponse, UploadChunkResponse, UploadCommitResponse, UploadStatusResponse,
};

use crate::AgentState;

// --- mint (master → agent, over mTLS) ---------------------------------------

pub async fn mint_upload_token(
    State(state): State<AgentState>,
    Json(req): Json<MintRequest>,
) -> Result<Json<MintResponse>, ApiError> {
    let ttl = req.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    let session = match (req.artifacts, req.config_digest, req.manifest_digest) {
        (Some(artifacts), Some(config_digest), Some(manifest_digest)) => state.upload_store.mint_layers(
            &req.project_id,
            &req.image_id,
            &req.node_id,
            ttl,
            artifacts,
            config_digest,
            manifest_digest,
        )?,
        _ => state.upload_store.mint(&req.project_id, &req.image_id, &req.node_id, ttl)?,
    };
    Ok(Json(MintResponse {
        token: session.token,
        expires_at: session.expires_at,
        chunk_size: state.upload_store.chunk_size(),
        bundle: session.layer_artifacts.is_some(),
    }))
}

// --- status / chunk / commit (public via Caddy, token-gated) ----------------

pub async fn upload_status(
    State(state): State<AgentState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Result<Json<UploadStatusResponse>, ApiError> {
    state.upload_store.bind_payload(
        &token,
        upload::payload_hash_header(&headers),
        upload::total_chunks_header(&headers),
    )?;
    let (received, total, expires_at) = state.upload_store.status(&token)?;
    Ok(Json(UploadStatusResponse {
        received: upload::sorted_indices(received),
        total,
        expires_at,
        chunk_size: state.upload_store.chunk_size(),
    }))
}

pub async fn upload_chunk(
    State(state): State<AgentState>,
    Path((token, index)): Path<(String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<UploadChunkResponse>, ApiError> {
    let total = upload::total_chunks_header(&headers);
    state.upload_store.bind_payload(&token, upload::payload_hash_header(&headers), total)?;
    let (received, total) = state.upload_store.write_chunk(&token, index, total, body).await?;
    Ok(Json(UploadChunkResponse { received: upload::sorted_indices(received), total }))
}

pub async fn commit_upload(
    State(state): State<AgentState>,
    Path(token): Path<String>,
) -> Result<Json<UploadCommitResponse>, ApiError> {
    let result = upload::commit_to_docker(&state.upload_store, &state.docker, &token).await;
    Ok(Json(upload::finish_commit(&state.upload_store, &token, result).await?))
}

// --- layer-mode artifacts (incremental deploy) -------------------------------

pub async fn blob_status(
    State(state): State<AgentState>,
    Path((token, digest)): Path<(String, String)>,
) -> Result<Json<UploadStatusResponse>, ApiError> {
    let (received, total, expires_at) = state.upload_store.layer_status(&token, &digest)?;
    Ok(Json(UploadStatusResponse {
        received: upload::sorted_indices(received),
        total,
        expires_at,
        chunk_size: state.upload_store.chunk_size(),
    }))
}

pub async fn blob_chunk(
    State(state): State<AgentState>,
    Path((token, digest, index)): Path<(String, String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<UploadChunkResponse>, ApiError> {
    let total = upload::total_chunks_header(&headers);
    let (received, total) = state.upload_store.write_layer_chunk(&token, &digest, index, total, body).await?;
    Ok(Json(UploadChunkResponse { received: upload::sorted_indices(received), total }))
}

#[derive(serde::Serialize)]
pub struct ArtifactCommitResponse {
    pub digest: String,
}

pub async fn blob_commit(
    State(state): State<AgentState>,
    Path((token, digest)): Path<(String, String)>,
) -> Result<Json<ArtifactCommitResponse>, ApiError> {
    let prep = state.upload_store.prepare_layer_commit(&token, &digest)?;
    let verified = digest.clone();
    tokio::task::spawn_blocking(move || {
        litebin_common::image_layout::verify_store_artifact_sync(
            &prep.chunks_dir,
            prep.total,
            &prep.digest,
            prep.compressed,
            &prep.blobstore,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("artifact verify task failed: {e}")))?
    .map_err(|e| ApiError::bad_request(format!("artifact verification failed: {e}")))?;
    state.upload_store.mark_artifact_done(&token, &verified);
    Ok(Json(ArtifactCommitResponse { digest: verified }))
}
