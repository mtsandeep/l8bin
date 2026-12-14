//! Direct-upload endpoint for the agent (used when the client uploads straight
//! to the agent node rather than relaying through the master).
//!
//! `mint_upload_token` lives on the **main mTLS router** (called by the master).
//! `status` / `chunk` / `commit` live on a **loopback/Docker-network-only** server
//! reached by the agent's Caddy on `:443` via the `/__l8b_upload/*` reverse-proxy
//! route. The token gates access; the management mTLS port is not involved.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
};
use litebin_common::error::ApiError;
use litebin_common::upload::{
    DEFAULT_TTL_SECS, MintRequest, MintResponse, PreparedCommit, UploadChunkResponse, UploadCommitResponse,
    UploadStatusResponse,
};

use crate::AgentState;

// --- mint (master → agent, over mTLS) ---------------------------------------

pub async fn mint_upload_token(
    State(state): State<AgentState>,
    Json(req): Json<MintRequest>,
) -> Result<Json<MintResponse>, ApiError> {
    let ttl = req.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    let session = state.upload_store.mint(&req.project_id, &req.image_id, &req.node_id, ttl)?;
    Ok(Json(MintResponse {
        token: session.token,
        expires_at: session.expires_at,
        chunk_size: state.upload_store.chunk_size(),
    }))
}

// --- status / chunk / commit (public via Caddy, token-gated) ----------------

pub async fn upload_status(
    State(state): State<AgentState>,
    Path(token): Path<String>,
) -> Result<Json<UploadStatusResponse>, ApiError> {
    let (received, total, expires_at) = state.upload_store.status(&token)?;
    Ok(Json(UploadStatusResponse {
        received: litebin_common::upload::sorted_indices(received),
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
    let total = litebin_common::upload::total_chunks_header(&headers);
    let (received, total) = state.upload_store.write_chunk(&token, index, total, body).await?;
    Ok(Json(UploadChunkResponse { received: litebin_common::upload::sorted_indices(received), total }))
}

pub async fn commit_upload(
    State(state): State<AgentState>,
    Path(token): Path<String>,
) -> Result<Json<UploadCommitResponse>, ApiError> {
    let PreparedCommit { dir, total, image_id, .. } = state.upload_store.prepare_commit(&token)?;

    // Concatenate staged chunks in order and stream into Docker, then resolve the id.
    let resolved = litebin_common::upload::load_staged(&state.docker, dir, total, &image_id)
        .await
        .map_err(|e| ApiError::internal(format!("image load failed: {e}")))?;

    state.upload_store.mark_committed(&token);
    state.upload_store.purge(&token).await;
    Ok(Json(UploadCommitResponse { image_id: resolved }))
}
