use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::HeaderMap,
};
use axum_login::AuthSession;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::nodes;
use crate::routes::manage::get_node_from_db;
use litebin_common::error::{ApiError, error_message};
use litebin_common::upload::{
    self, AGENT_UPLOAD_PREFIX, DEFAULT_TTL_SECS, MintRequest, UploadChunkResponse, UploadCommitResponse,
    UploadStatusResponse,
};

#[derive(Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
pub struct UploadQueryParams {
    pub project_id: String,
    pub image_id: String,
    pub node_id: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct UploadResponse {
    pub image_id: String,
}

#[utoipa::path(
    post,
    path = "/images/upload",
    description = "Upload a Docker image tarball for a project (loaded into the target node's Docker).",
    params(UploadQueryParams),
    responses(
        (status = 200, description = "Image uploaded", body = UploadResponse),
        (status = 401, description = "Authentication required"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn upload_image(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<UploadQueryParams>,
    body: Body,
) -> Result<Json<UploadResponse>, ApiError> {
    // Auth: session first, then deploy token fallback
    let _user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => match crate::auth::extract_deploy_token(&state, &headers, &params.project_id).await {
            Some(uid) => uid,
            None => return Err(ApiError::unauthorized("Authentication required")),
        },
    };

    let node_id = params.node_id.as_deref().unwrap_or("local");
    let image_id = params.image_id;

    if node_id == "local" {
        // Local path: stream body directly to Docker to load the image
        let byte_stream = body.into_data_stream();
        if let Err(e) = state.docker.load_image(byte_stream).await {
            tracing::error!(error = %e, project = %params.project_id, "failed to load image");
            return Err(ApiError::internal(format!("failed to load image: {e}")));
        }
        // Resolve the tag to the actual image ID Docker assigned.
        // OCI format tars may have a different manifest digest than the local config digest,
        // so we inspect by the tag to get the server-side image ID.
        let resolved_id = state.docker.inspect_image_id(&image_id).await.map_err(|e| {
            tracing::error!(error = %e, image_id = %image_id, project = %params.project_id, "image loaded but inspect failed");
            ApiError::internal(format!("image loaded but inspect failed: {e}"))
        })?;
        Ok(Json(UploadResponse { image_id: resolved_id }))
    } else {
        // Remote path: stream body to agent via channel bridge
        let resolved_id = stream_to_agent(&state, node_id, body, &image_id).await?;
        Ok(Json(UploadResponse { image_id: resolved_id }))
    }
}

async fn stream_to_agent(state: &AppState, node_id: &str, body: Body, image_id: &str) -> Result<String, ApiError> {
    use litebin_common::types::Node;

    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::service_unavailable(format!("node '{}' not found", node_id)))?;

    let client = nodes::client::get_node_client(&state.node_clients, node_id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;

    let agent = nodes::client::AgentClient::new(client, &node, &state.config);

    // Stream the body through a channel to avoid buffering the entire image in RAM.
    // axum::Body is !Sync, so we can't wrap it directly in reqwest::Body.
    // Instead, spawn a task that reads chunks from axum Body and sends them
    // through a bounded mpsc channel, then wrap the receiver as a reqwest body.
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<axum::body::Bytes, std::io::Error>>(8);

    tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let _ = tx.send(chunk.map_err(std::io::Error::other)).await;
        }
    });

    let streaming_body = reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx));

    // Agent returns the resolved image ID (tag → actual Docker-assigned sha256)
    let agent_resp = match agent.load_image_stream(image_id, streaming_body).await {
        Ok(resp) => resp,
        Err(nodes::client::AgentClientError::Status { body, .. }) => {
            return Err(ApiError::internal(format!("agent image load failed: {}", error_message(&body))));
        }
        Err(e) => return Err(e.into()),
    };
    let resolved_id = if agent_resp.image_id.is_empty() { image_id.to_string() } else { agent_resp.image_id };

    Ok(resolved_id)
}

// =============================================================================
// Chunked, resumable upload (local + relay). Direct-to-agent uploads are minted
// by the agent itself; the broker below just hands the client the agent URL.
// =============================================================================

/// Decide where an image should upload and return a target descriptor. The client
/// then chunks to `{base}/{token}/...`. For local/relay the base is the master
/// (`base_url` absent); for direct it is the agent's public upload URL + CA.
#[derive(Deserialize)]
pub struct UploadTargetRequest {
    pub project_id: String,
    pub image_id: String,
    pub node_id: Option<String>,
    /// `"direct"` or `"relay"`. Defaults to direct when the node supports it.
    #[serde(default)]
    pub mode: Option<String>,
    /// Ordered layer diffIDs for the incremental (layer) upload path. Omitted by old CLIs.
    #[serde(default)]
    pub layers: Option<Vec<String>>,
    #[serde(default)]
    pub config_digest: Option<String>,
    #[serde(default)]
    pub manifest_digest: Option<String>,
}

#[derive(Serialize)]
pub struct UploadTargetResponse {
    pub mode: String,
    /// Concrete node the image will land on — echo it in the deploy request.
    pub node_id: String,
    pub token: String,
    pub chunk_size: u64,
    pub expires_at: i64,
    /// Present only for direct uploads (agent public base URL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Present only for direct uploads (agent CA PEM for the client to trust).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_pem: Option<String>,
    /// Present when the broker accepted the layer path; absent = upload the full tar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layers: Option<LayerUploadPlan>,
}

/// Broker's incremental-upload decision for one image on one node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerUploadPlan {
    /// Image already present on the node — upload nothing.
    pub image_present: bool,
    /// Docker-resolved ID when `image_present` is true (may be `manifest_digest` on containerd).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    /// Layer diffIDs the node lacks, in stack order.
    pub missing_layers: Vec<String>,
    /// Artifact digests this token accepts (missing layers + config + manifest).
    pub artifacts: Vec<String>,
}

pub async fn upload_target(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<UploadTargetRequest>,
) -> Result<Json<UploadTargetResponse>, ApiError> {
    // Auth: session first, then deploy token fallback (same as upload_image).
    let _user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => match crate::auth::extract_deploy_token(&state, &headers, &req.project_id).await {
            Some(uid) => uid,
            None => return Err(ApiError::unauthorized("Authentication required")),
        },
    };

    // Same resolution as the deploy will use, so the image lands where the container runs.
    let sticky_node_id: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT node_id FROM projects WHERE id = ?")
            .bind(&req.project_id)
            .fetch_optional(&state.db)
            .await?
            .flatten();
    let node_id = nodes::selector::select_node_for_sticky(&state.db, sticky_node_id.as_deref(), req.node_id.clone())
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    // Optional incremental path: ask the target node what it already has.
    let plan = match (req.layers.as_deref(), req.config_digest.as_deref(), req.manifest_digest.as_deref()) {
        (Some(layers), Some(config_digest), Some(manifest_digest)) => {
            plan_layer_upload(&state, &node_id, config_digest, layers, manifest_digest).await
        }
        _ => None,
    };
    // Mint a layer session only when at least one layer is already on the node;
    // when 0 layers match (or the image is already present), mint a plain session.
    let total_layers = req.layers.as_ref().map_or(0, Vec::len);
    let layered = plan
        .as_ref()
        .filter(|p| !p.image_present && p.missing_layers.len() < total_layers)
        .map(|p| (p.artifacts.clone(), req.config_digest.clone(), req.manifest_digest.clone()));

    // Local node: stage on master, load to master Docker at commit.
    if node_id == nodes::selector::LOCAL_NODE {
        let s = match &layered {
            Some((artifacts, config_digest, manifest_digest)) => state.upload_store.mint_layers(
                &req.project_id,
                &req.image_id,
                "local",
                DEFAULT_TTL_SECS,
                artifacts.clone(),
                config_digest.clone().unwrap_or_default(),
                manifest_digest.clone().unwrap_or_default(),
            )?,
            None => state.upload_store.mint(&req.project_id, &req.image_id, "local", DEFAULT_TTL_SECS)?,
        };
        return Ok(Json(UploadTargetResponse {
            mode: "local".into(),
            node_id: nodes::selector::LOCAL_NODE.to_string(),
            token: s.token,
            chunk_size: state.upload_store.chunk_size(),
            expires_at: s.expires_at,
            base_url: None,
            ca_pem: None,
            layers: plan,
        }));
    }

    // Remote node.
    let node = get_node_from_db(&state.db, &node_id).await?;

    let want_direct = req.mode.as_deref() != Some("relay");
    let has_public_ip = node.public_ip.as_deref().filter(|s| !s.is_empty()).is_some();
    let has_ca = !state.config.ca_cert_path.is_empty();

    if want_direct && has_public_ip && has_ca {
        // Direct: ask the agent to mint a token.
        let client = nodes::client::get_node_client(&state.node_clients, &node_id)
            .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;
        let agent = nodes::client::AgentClient::new(client, &node, &state.config);
        let mint_req = MintRequest {
            project_id: req.project_id.clone(),
            image_id: req.image_id.clone(),
            node_id: node_id.clone(),
            ttl_secs: Some(DEFAULT_TTL_SECS),
            artifacts: layered.as_ref().map(|(a, _, _)| a.clone()),
            config_digest: req.config_digest.clone(),
            manifest_digest: req.manifest_digest.clone(),
        };
        let mint_resp = match agent.mint_upload_token(&mint_req).await {
            Ok(v) => v,
            Err(nodes::client::AgentClientError::Status { body, .. }) => {
                return Err(ApiError::bad_gateway(format!("agent mint failed: {}", error_message(&body))));
            }
            Err(e) => return Err(e.into()),
        };
        let ca_pem = std::fs::read_to_string(&state.config.ca_cert_path).ok();
        let public_ip = node.public_ip.as_deref().unwrap_or("");
        return Ok(Json(UploadTargetResponse {
            mode: "direct".into(),
            node_id: node_id.clone(),
            token: mint_resp.token,
            chunk_size: mint_resp.chunk_size,
            expires_at: mint_resp.expires_at,
            base_url: Some(format!("https://{public_ip}{AGENT_UPLOAD_PREFIX}")),
            ca_pem,
            layers: plan,
        }));
    }

    // Relay: stage on master, stream assembled tar to the agent at commit.
    // Master cannot hydrate layers from a remote agent's Docker store, so relay uses
    // full-tar upload unless the exact image is already present on the agent.
    let relay_plan = plan.filter(|p| p.image_present);
    let s = state.upload_store.mint(&req.project_id, &req.image_id, &node_id, DEFAULT_TTL_SECS)?;
    Ok(Json(UploadTargetResponse {
        mode: "relay".into(),
        node_id: node_id.clone(),
        token: s.token,
        chunk_size: state.upload_store.chunk_size(),
        expires_at: s.expires_at,
        base_url: None,
        ca_pem: None,
        layers: relay_plan,
    }))
}

/// Decide the incremental-upload plan by asking the target node's inventory.
/// Presence is matched on the exact image config digest, never the tag — a node
/// can still hold an older build under the same tag. `None` = inventory
/// unavailable (old agent, unreachable) → caller falls back to full tar.
async fn inspect_present_image_id(
    state: &AppState,
    node_id: &str,
    config_digest: &str,
    manifest_digest: &str,
) -> Option<Option<String>> {
    let candidates = [config_digest, manifest_digest];
    if node_id == nodes::selector::LOCAL_NODE {
        for digest in candidates {
            if matches!(state.docker.inspect_image_id(digest).await, Ok(id) if id == digest) {
                return Some(Some(digest.to_string()));
            }
        }
        return Some(None);
    }
    let agent = remote_agent(state, node_id).await.ok()?;
    for digest in candidates {
        match agent.inspect_image(digest).await {
            Ok(info) if info.image_id == digest => return Some(Some(info.image_id)),
            Ok(_) => {}
            Err(nodes::client::AgentClientError::Status { code, .. }) if code.as_u16() == 404 => {}
            Err(_) => return None,
        }
    }
    Some(None)
}

async fn plan_layer_upload(
    state: &AppState,
    node_id: &str,
    config_digest: &str,
    layers: &[String],
    manifest_digest: &str,
) -> Option<LayerUploadPlan> {
    if let Some(present_id) = inspect_present_image_id(state, node_id, config_digest, manifest_digest).await? {
        return Some(LayerUploadPlan {
            image_present: true,
            image_id: Some(present_id),
            missing_layers: Vec::new(),
            artifacts: Vec::new(),
        });
    }
    let inventory = crate::routes::nodes::node_layer_inventory(state, node_id).await.ok()?;
    let have: std::collections::HashSet<&str> = inventory.iter().map(String::as_str).collect();
    let missing_layers: Vec<String> = layers.iter().filter(|l| !have.contains(l.as_str())).cloned().collect();
    let mut artifacts: Vec<String> = missing_layers.clone();
    for digest in [config_digest, manifest_digest] {
        if !artifacts.iter().any(|a| a == digest) {
            artifacts.push(digest.to_string());
        }
    }
    Some(LayerUploadPlan { image_present: false, image_id: None, missing_layers, artifacts })
}

async fn remote_agent(state: &AppState, node_id: &str) -> Result<nodes::client::AgentClient, ApiError> {
    use litebin_common::types::Node;
    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::service_unavailable(format!("node '{node_id}' not found")))?;
    let client = nodes::client::get_node_client(&state.node_clients, node_id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;
    Ok(nodes::client::AgentClient::new(client, &node, &state.config))
}

/// `GET /images/upload/{token}/status` — which chunks the server already has.
pub async fn chunk_status(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<UploadStatusResponse>, ApiError> {
    let (received, total, expires_at) = state.upload_store.status(&token)?;
    Ok(Json(UploadStatusResponse {
        received: upload::sorted_indices(received),
        total,
        expires_at,
        chunk_size: state.upload_store.chunk_size(),
    }))
}

/// `POST /images/upload/{token}/chunk/{index}` — idempotent chunk write.
pub async fn chunk_upload(
    State(state): State<AppState>,
    Path((token, index)): Path<(String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<UploadChunkResponse>, ApiError> {
    let total = upload::total_chunks_header(&headers);
    let (received, total) = state.upload_store.write_chunk(&token, index, total, body).await?;
    Ok(Json(UploadChunkResponse { received: upload::sorted_indices(received), total }))
}

/// `POST /images/upload/{token}/commit` — assemble + load (local) or stream to agent (relay).
pub async fn chunk_commit(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<UploadCommitResponse>, ApiError> {
    if state.upload_store.session_is_layered(&token)? {
        let prep = state.upload_store.prepare_layers_commit(&token)?;
        let resolved = if prep.node_id == "local" {
            commit_layers_local(&state, &prep).await?
        } else {
            commit_layers_relay(&state, &prep).await?
        };
        state.upload_store.mark_committed(&token);
        state.upload_store.purge(&token).await;
        return Ok(Json(UploadCommitResponse { image_id: resolved }));
    }
    let prep = state.upload_store.prepare_commit(&token)?;

    let resolved = if prep.node_id == "local" {
        upload::load_staged(&state.docker, prep.dir.clone(), prep.total, &prep.image_id)
            .await
            .map_err(|e| ApiError::internal(format!("image load failed: {e}")))?
    } else {
        relay_load_to_agent(&state, &prep.node_id, prep.dir.clone(), prep.total, &prep.image_id).await?
    };

    state.upload_store.mark_committed(&token);
    state.upload_store.purge(&token).await;
    Ok(Json(UploadCommitResponse { image_id: resolved }))
}

/// Concatenate staged chunks and stream them to a remote agent's `/images/load`,
/// returning the resolved image id. Used for relay commits.
async fn relay_load_to_agent(
    state: &AppState,
    node_id: &str,
    dir: std::path::PathBuf,
    total: u64,
    image_id: &str,
) -> Result<String, ApiError> {
    use litebin_common::types::Node;

    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::service_unavailable(format!("node '{}' not found", node_id)))?;

    let client = nodes::client::get_node_client(&state.node_clients, node_id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;

    let agent = nodes::client::AgentClient::new(client, &node, &state.config);

    // Stream assembled chunks straight to the agent (no extra full-file buffering).
    let stream = upload::chunk_stream(dir, total);
    let body = reqwest::Body::wrap_stream(stream);

    let agent_resp = match agent.load_image_stream(image_id, body).await {
        Ok(resp) => resp,
        Err(nodes::client::AgentClientError::Status { body, .. }) => {
            return Err(ApiError::internal(format!("agent image load failed: {}", error_message(&body))));
        }
        Err(e) => return Err(e.into()),
    };
    Ok(if agent_resp.image_id.is_empty() { image_id.to_string() } else { agent_resp.image_id })
}

// ── Layer-mode upload endpoints (incremental deploy) ─────────────────────────

/// `GET /images/upload/{token}/blob/{digest}/status` — chunks the server has for one artifact.
pub async fn blob_status(
    State(state): State<AppState>,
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

/// `POST /images/upload/{token}/blob/{digest}/chunk/{index}` — one artifact chunk.
pub async fn blob_chunk(
    State(state): State<AppState>,
    Path((token, digest, index)): Path<(String, String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<UploadChunkResponse>, ApiError> {
    let total = upload::total_chunks_header(&headers);
    let (received, total) = state.upload_store.write_layer_chunk(&token, &digest, index, total, body).await?;
    Ok(Json(UploadChunkResponse { received: upload::sorted_indices(received), total }))
}

#[derive(Serialize)]
pub struct ArtifactCommitResponse {
    pub digest: String,
}

/// `POST /images/upload/{token}/blob/{digest}/commit` — verify a staged artifact into
/// the blob store (layers gunzipped + checked against their diffID).
pub async fn blob_commit(
    State(state): State<AppState>,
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

/// Hydrate any cached layers from local Docker, assemble the tar, and load it.
async fn commit_layers_local(state: &AppState, prep: &upload::PreparedLayersCommit) -> Result<String, ApiError> {
    state
        .docker
        .hydrate_layers_to_blobstore(&prep.blobstore, &prep.config_digest)
        .await
        .map_err(|e| ApiError::internal(format!("layer hydration failed: {e}")))?;
    let tar_path = prep.blobstore.join(format!("load-{}.tar", uuid::Uuid::new_v4().simple()));
    let blobstore = prep.blobstore.clone();
    let manifest_digest = prep.manifest_digest.clone();
    let out = tar_path.clone();
    tokio::task::spawn_blocking(move || {
        litebin_common::image_layout::write_partial_image_tar(&blobstore, &manifest_digest, &out)
    })
    .await
    .map_err(|e| ApiError::internal(format!("assemble task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("image assemble failed: {e}")))?;

    let res = state.docker.load_partial_image(&tar_path, &prep.config_digest).await;
    let _ = tokio::fs::remove_file(&tar_path).await;
    let resolved = res.map_err(|e| ApiError::internal(format!("image load failed: {e}")))?;
    // Partial tars load untagged; move the service tag onto the new build so
    // project-delete image cleanup and `docker images` reflect the live image.
    if !prep.image_id.is_empty()
        && !prep.image_id.starts_with("sha256:")
        && let Err(e) = state.docker.tag_image(&resolved, &prep.image_id).await
    {
        tracing::warn!(image = %prep.image_id, error = %e, "layered commit: service tag not updated");
    }
    Ok(resolved)
}

/// Assemble the partial image tar and stream it to the target agent's `/images/load`.
async fn commit_layers_relay(state: &AppState, prep: &upload::PreparedLayersCommit) -> Result<String, ApiError> {
    let tar_path = prep.blobstore.join(format!("load-{}.tar", uuid::Uuid::new_v4().simple()));
    let blobstore = prep.blobstore.clone();
    let manifest_digest = prep.manifest_digest.clone();
    let out = tar_path.clone();
    tokio::task::spawn_blocking(move || {
        litebin_common::image_layout::write_partial_image_tar(&blobstore, &manifest_digest, &out)
    })
    .await
    .map_err(|e| ApiError::internal(format!("assemble task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("image assemble failed: {e}")))?;

    let agent = remote_agent(state, &prep.node_id).await?;
    let body = reqwest::Body::wrap_stream(upload::file_stream(tar_path.clone()));
    let resp = agent.load_image_stream(&prep.config_digest, body).await;
    let _ = tokio::fs::remove_file(&tar_path).await;
    let resp = match resp {
        Ok(resp) => resp,
        Err(nodes::client::AgentClientError::Status { body, .. }) => {
            return Err(ApiError::internal(format!("agent image load failed: {}", error_message(&body))));
        }
        Err(e) => return Err(e.into()),
    };
    Ok(if resp.image_id.is_empty() { prep.config_digest.clone() } else { resp.image_id })
}

// ── Image layers ─────────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
pub struct ImageLayersParams {
    /// Image ID, tag, or repo digest.
    pub image: String,
    /// Node ID (default `local`).
    pub node_id: Option<String>,
    /// Skip the cache fallback.
    pub refresh: Option<bool>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ImageLayersBody {
    pub image_id: String,
    /// Ordered layer diffIDs (bottom → top).
    pub layers: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/images/layers",
    description = "Image ID and ordered layer diffIDs for an image on a node.",
    params(ImageLayersParams),
    responses(
        (status = 200, description = "Image ID and ordered layer diffIDs", body = ImageLayersBody),
        (status = 404, description = "Image or node not found"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Node unavailable"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn image_layers(
    State(state): State<AppState>,
    Query(params): Query<ImageLayersParams>,
) -> Result<Json<ImageLayersBody>, ApiError> {
    let node_id = params.node_id.clone().unwrap_or_else(|| "local".to_string());
    let refresh = params.refresh.unwrap_or(false);

    // Unknown node is a 404, never a cache hit.
    let remote_node = if node_id == "local" {
        None
    } else {
        let node = sqlx::query_as::<_, litebin_common::types::Node>("SELECT * FROM nodes WHERE id = ?")
            .bind(&node_id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("node '{node_id}' not found")))?;
        Some(node)
    };

    let fetched: Result<(String, Vec<String>), ApiError> =
        match &remote_node {
            None => state
                .docker
                .inspect_image_layers(&params.image)
                .await
                .map_err(|e| ApiError::not_found(format!("image not found: {e}"))),
            Some(node) => match nodes::client::get_node_client(&state.node_clients, &node_id) {
                Err(e) => Err(ApiError::service_unavailable(format!("node client not available: {e}"))),
                Ok(client) => {
                    let agent = nodes::client::AgentClient::new(client, node, &state.config);
                    agent.image_layers(&params.image).await.map(|r| (r.image_id, r.layers)).map_err(|e| {
                        ApiError::service_unavailable(format!("failed to resolve image layers on agent: {e}"))
                    })
                }
            },
        };

    match fetched {
        Ok((image_id, layers)) => {
            let layers_json = serde_json::to_string(&layers).unwrap_or_else(|_| "[]".to_string());
            sqlx::query(
                "INSERT INTO image_layers (image_id, layers) VALUES (?, ?) \
                 ON CONFLICT(image_id) DO UPDATE SET layers = excluded.layers, created_at = datetime('now')",
            )
            .bind(&image_id)
            .bind(&layers_json)
            .execute(&state.db)
            .await?;
            Ok(Json(ImageLayersBody { image_id, layers }))
        }
        Err(e) => {
            // Fall back to the recorded manifest for image-ID refs.
            if !refresh && params.image.starts_with("sha256:") {
                let cached = sqlx::query_scalar::<_, String>("SELECT layers FROM image_layers WHERE image_id = ?")
                    .bind(&params.image)
                    .fetch_optional(&state.db)
                    .await?;
                if let Some(layers_json) = cached
                    && let Ok(layers) = serde_json::from_str::<Vec<String>>(&layers_json)
                {
                    return Ok(Json(ImageLayersBody { image_id: params.image.clone(), layers }));
                }
            }
            Err(e)
        }
    }
}
