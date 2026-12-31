//! Shared chunked, resumable upload primitives used by both the orchestrator
//! (local + relay uploads) and the agent (direct uploads).
//!
//! A client splits an image tar into fixed-size chunks and POSTs them to
//! `{base}/{token}/chunk/{index}`. A client that sends [`PAYLOAD_HASH_HEADER`] has its
//! chunks staged under a directory named by project, image, content hash and chunk
//! size, so a restarted client resumes the same partial upload and chunks of different
//! content or sizes never mix. Without the header, staging belongs to that one token.
//! `commit` concatenates the chunks in order and either loads them into local Docker
//! (local/direct) or streams them to a remote agent's `/images/load` (relay).
//!
//! A layer session takes its missing layers, config and manifest either as one bundle
//! through the same chunk routes ([`crate::image_layout::write_upload_bundle`]) or, from
//! older clients, one artifact at a time through the `blob/{digest}` routes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;
use futures_util::Stream;
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::docker::DockerManager;
use crate::error::ApiError;

/// Default chunk size: 16 MiB. A chunk is held in memory while its request is handled,
/// so this bounds server memory; a 5 GiB image is 320 chunks, and a dropped one is
/// cheap to resend.
pub const DEFAULT_CHUNK_SIZE: usize = 16 * 1024 * 1024;

/// Default idle lifetime of a session: 90 minutes since its last chunk. Short enough to
/// bound orphaned staging, while an upload that keeps moving is never cut off.
pub const DEFAULT_TTL_SECS: i64 = 90 * 60;

/// Hard cap on a session's age, however active it is.
const MAX_SESSION_SECS: i64 = 24 * 60 * 60;

/// Max accepted request body for chunk uploads (3× the chunk size, so a full chunk
/// plus headroom always fits under axum's body limit).
pub const MAX_UPLOAD_BODY: usize = DEFAULT_CHUNK_SIZE * 3;

// ── Protocol surface: paths, segments, header ───────────────────────────────
// All upload-related paths live here so the contract between client, master, and
// agent is discoverable in one place. Route registration (server) and URL
// construction (client) both derive from these.

/// URL prefix for chunk requests served by the agent (direct uploads), reached via
/// the agent Caddy on `:443`.
pub const AGENT_UPLOAD_PREFIX: &str = "/__l8b_upload";
/// URL prefix for chunk requests served by the master (local + relay uploads).
pub const MASTER_UPLOAD_PREFIX: &str = "/images/upload";
/// Agent route (called by the master over mTLS) that mints a direct-upload token.
pub const MINT_PATH: &str = "/internal/mint-upload-token";

/// Sub-path segment naming the status/chunk/commit operations.
pub const SEG_STATUS: &str = "status";
pub const SEG_CHUNK: &str = "chunk";
pub const SEG_COMMIT: &str = "commit";

/// Request header carrying the total chunk count on each chunk POST.
pub const TOTAL_CHUNKS_HEADER: &str = "x-total-chunks";
/// Request header carrying the hex SHA-256 of the whole payload being chunked.
pub const PAYLOAD_HASH_HEADER: &str = "x-payload-sha256";

/// Build a server-side route pattern (`{prefix}/{token}/{seg}`) for axum registration.
fn route_pattern(prefix: &str, seg: &str) -> String {
    format!("{prefix}/{{token}}/{seg}")
}

/// `…/chunk/{index}` route pattern.
fn chunk_route_pattern(prefix: &str) -> String {
    format!("{prefix}/{{token}}/{SEG_CHUNK}/{{index}}")
}

/// Route patterns for the agent's loopback upload server.
pub fn agent_status_route() -> String {
    route_pattern(AGENT_UPLOAD_PREFIX, SEG_STATUS)
}
pub fn agent_chunk_route() -> String {
    chunk_route_pattern(AGENT_UPLOAD_PREFIX)
}
pub fn agent_commit_route() -> String {
    route_pattern(AGENT_UPLOAD_PREFIX, SEG_COMMIT)
}

/// Route patterns for the master's chunk endpoints.
pub fn master_status_route() -> String {
    route_pattern(MASTER_UPLOAD_PREFIX, SEG_STATUS)
}
pub fn master_chunk_route() -> String {
    chunk_route_pattern(MASTER_UPLOAD_PREFIX)
}
pub fn master_commit_route() -> String {
    route_pattern(MASTER_UPLOAD_PREFIX, SEG_COMMIT)
}

/// Client URL builders (`{base}/{token}/{seg}`), where `base` is the prefix the
/// broker returned (agent public URL for direct, master server for local/relay).
pub fn status_url(base: &str, token: &str) -> String {
    format!("{base}/{token}/{SEG_STATUS}")
}
pub fn chunk_url(base: &str, token: &str, index: u64) -> String {
    format!("{base}/{token}/{SEG_CHUNK}/{index}")
}
pub fn commit_url(base: &str, token: &str) -> String {
    format!("{base}/{token}/{SEG_COMMIT}")
}

// ── Layer (artifact) upload routes: same token, scoped by digest ────────────

fn blob_route_pattern(prefix: &str, seg: &str) -> String {
    format!("{prefix}/{{token}}/blob/{{digest}}/{seg}")
}

fn blob_chunk_route_pattern(prefix: &str) -> String {
    format!("{prefix}/{{token}}/blob/{{digest}}/{SEG_CHUNK}/{{index}}")
}

pub fn agent_blob_status_route() -> String {
    blob_route_pattern(AGENT_UPLOAD_PREFIX, SEG_STATUS)
}
pub fn agent_blob_chunk_route() -> String {
    blob_chunk_route_pattern(AGENT_UPLOAD_PREFIX)
}
pub fn agent_blob_commit_route() -> String {
    blob_route_pattern(AGENT_UPLOAD_PREFIX, SEG_COMMIT)
}
pub fn master_blob_status_route() -> String {
    blob_route_pattern(MASTER_UPLOAD_PREFIX, SEG_STATUS)
}
pub fn master_blob_chunk_route() -> String {
    blob_chunk_route_pattern(MASTER_UPLOAD_PREFIX)
}
pub fn master_blob_commit_route() -> String {
    blob_route_pattern(MASTER_UPLOAD_PREFIX, SEG_COMMIT)
}

/// Client URL builders for per-artifact uploads (`{base}/{token}/blob/{digest}/{seg}`).
pub fn blob_status_url(base: &str, token: &str, digest: &str) -> String {
    format!("{base}/{token}/blob/{digest}/{SEG_STATUS}")
}
pub fn blob_chunk_url(base: &str, token: &str, digest: &str, index: u64) -> String {
    format!("{base}/{token}/blob/{digest}/{SEG_CHUNK}/{index}")
}
pub fn blob_commit_url(base: &str, token: &str, digest: &str) -> String {
    format!("{base}/{token}/blob/{digest}/{SEG_COMMIT}")
}

/// Read the `X-Total-Chunks` header from a request.
pub fn total_chunks_header(headers: &HeaderMap) -> Option<u64> {
    headers.get(TOTAL_CHUNKS_HEADER).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok())
}

/// Read the `X-Payload-Sha256` header from a request.
pub fn payload_hash_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(PAYLOAD_HASH_HEADER).and_then(|v| v.to_str().ok())
}

/// Sort a chunk-index set into a stable ascending Vec for JSON responses.
pub fn sorted_indices(set: HashSet<u64>) -> Vec<u64> {
    let mut v: Vec<u64> = set.into_iter().collect();
    v.sort_unstable();
    v
}

// ── Protocol request/response types ─────────────────────────────────────────

/// `POST /internal/mint-upload-token` body (master → agent).
#[derive(Debug, Serialize, Deserialize)]
pub struct MintRequest {
    pub project_id: String,
    pub image_id: String,
    pub node_id: String,
    #[serde(default)]
    pub ttl_secs: Option<i64>,
    /// Layer-mode artifacts (diffIDs + config + manifest digests). `None` = whole-tar session.
    #[serde(default)]
    pub artifacts: Option<Vec<String>>,
    #[serde(default)]
    pub config_digest: Option<String>,
    #[serde(default)]
    pub manifest_digest: Option<String>,
}

/// Layer-mode session state: which artifacts the token may upload and their progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerArtifacts {
    pub allowed: Vec<String>,
    pub totals: HashMap<String, u64>,
    pub done: HashSet<String>,
    pub config_digest: String,
    pub manifest_digest: String,
}

impl LayerArtifacts {
    /// Artifacts are gzip-compressed layer blobs unless they are the config or manifest.
    pub fn is_compressed(&self, digest: &str) -> bool {
        digest != self.config_digest && digest != self.manifest_digest
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MintResponse {
    pub token: String,
    pub expires_at: i64,
    pub chunk_size: u64,
    /// The token accepts all artifacts as one bundle. Absent from older agents.
    #[serde(default)]
    pub bundle: bool,
}

/// `GET …/status` response.
#[derive(Debug, Serialize)]
pub struct UploadStatusResponse {
    pub received: Vec<u64>,
    pub total: Option<u64>,
    pub expires_at: i64,
    pub chunk_size: u64,
}

/// `POST …/chunk/{index}` response.
#[derive(Debug, Serialize)]
pub struct UploadChunkResponse {
    pub received: Vec<u64>,
    pub total: Option<u64>,
}

/// `POST …/commit` response.
#[derive(Debug, Serialize)]
pub struct UploadCommitResponse {
    pub image_id: String,
    pub timings: CommitTimings,
}

/// Where the time of a commit went, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommitTimings {
    /// Unpacking and verifying a bundle.
    pub unpack_ms: u64,
    /// Exporting layers the node already had out of its Docker store.
    pub export_ms: u64,
    /// Putting the image tar back together.
    pub rebuild_ms: u64,
    /// `docker load`; for relay uploads this includes streaming to the agent.
    pub load_ms: u64,
}

impl CommitTimings {
    pub fn total_ms(&self) -> u64 {
        self.unpack_ms + self.export_ms + self.rebuild_ms + self.load_ms
    }
}

pub fn elapsed_ms(since: std::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// In-memory record of an in-progress (or completed) upload session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSession {
    pub token: String,
    pub project_id: String,
    pub image_id: String,
    pub node_id: String,
    /// Chunk indices present on disk.
    pub received: HashSet<u64>,
    /// Total chunk count, learned from the client via the `X-Total-Chunks` header.
    pub total: Option<u64>,
    pub committed: bool,
    pub created_at: i64,
    pub expires_at: i64,
    /// Idle lifetime; every chunk moves `expires_at` this far ahead.
    pub ttl_secs: i64,
    /// Hex SHA-256 of the payload, once the client named it.
    pub payload_sha256: Option<String>,
    /// Name of the chunk staging dir under the staging root.
    pub staging: String,
    #[serde(default)]
    pub layer_artifacts: Option<LayerArtifacts>,
}

impl UploadSession {
    pub fn is_expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }

    fn touch(&mut self) {
        let now = chrono::Utc::now().timestamp();
        self.expires_at = (now + self.ttl_secs).min(self.created_at + MAX_SESSION_SECS).max(self.expires_at);
    }

    /// Staging dir of the per-artifact chunks and the verified blobs.
    fn layers_dir_name(&self) -> String {
        format!("{}-layers", token_dir_name(&self.project_id, &self.image_id, &self.token))
    }
}

/// Resolved, validated commit context returned by [`UploadStore::prepare_commit`].
#[derive(Debug)]
pub struct PreparedCommit {
    pub dir: PathBuf,
    pub total: u64,
    pub project_id: String,
    pub image_id: String,
    pub node_id: String,
}

/// Resolved context for finalizing one layer-mode artifact.
#[derive(Debug)]
pub struct PreparedLayerArtifact {
    pub chunks_dir: PathBuf,
    pub total: u64,
    pub digest: String,
    pub compressed: bool,
    pub blobstore: PathBuf,
}

/// Resolved context for unpacking a bundle into the session's blob store.
#[derive(Debug)]
struct PreparedBundle {
    chunks_dir: PathBuf,
    total: u64,
    artifacts: LayerArtifacts,
    blobstore: PathBuf,
}

/// Resolved context for the layer-mode image commit (assemble + load).
#[derive(Debug)]
pub struct PreparedLayersCommit {
    pub blobstore: PathBuf,
    pub artifacts: Vec<String>,
    pub config_digest: String,
    pub manifest_digest: String,
    pub project_id: String,
    pub image_id: String,
    pub node_id: String,
}

/// Errors that map cleanly to HTTP responses in the handlers.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("unknown or expired upload token")]
    NotFound,
    #[error("upload session expired")]
    Expired,
    #[error("upload session already committed")]
    AlreadyCommitted,
    #[error("missing chunks: {0}")]
    MissingChunks(String),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl UploadError {
    /// HTTP status this error maps to. Shared so the agent and master stay consistent.
    pub fn status(&self) -> http::StatusCode {
        use http::StatusCode;
        match self {
            UploadError::NotFound => StatusCode::NOT_FOUND,
            UploadError::Expired => StatusCode::GONE,
            UploadError::AlreadyCommitted | UploadError::MissingChunks(_) => StatusCode::CONFLICT,
            UploadError::Invalid(_) => StatusCode::BAD_REQUEST,
            UploadError::Io(_) | UploadError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// The same mapping as an `ApiError`, so a handler can return an upload
/// failure with `?`.
impl From<UploadError> for ApiError {
    fn from(error: UploadError) -> Self {
        Self::new(error.status(), error.to_string())
    }
}

/// In-memory store of upload sessions, backed by on-disk chunk staging.
///
/// Sessions are keyed by token in memory. A session starts with a staging dir of its
/// own; once the client names its payload ([`Self::bind_payload`]) it moves to the dir
/// for that content, and `received` is rebuilt from what is already on disk.
pub struct UploadStore {
    sessions: Arc<DashMap<String, UploadSession>>,
    staging_root: PathBuf,
    chunk_size: u64,
}

impl UploadStore {
    pub fn new<P: Into<PathBuf>>(staging_root: P, chunk_size: usize) -> std::io::Result<Self> {
        let staging_root = staging_root.into();
        std::fs::create_dir_all(&staging_root)?;
        Ok(Self { sessions: Arc::new(DashMap::new()), staging_root, chunk_size: chunk_size as u64 })
    }

    pub fn chunk_size(&self) -> u64 {
        self.chunk_size
    }

    /// Mint a whole-tar session.
    pub fn mint(
        &self,
        project_id: &str,
        image_id: &str,
        node_id: &str,
        ttl_secs: i64,
    ) -> Result<UploadSession, UploadError> {
        Ok(self.insert_session(project_id, image_id, node_id, ttl_secs, None))
    }

    /// Mint a layer-mode session: one token authorizing upload of `artifacts` (missing
    /// layer diffIDs + config + manifest digests), as one bundle or one by one.
    #[allow(clippy::too_many_arguments)]
    pub fn mint_layers(
        &self,
        project_id: &str,
        image_id: &str,
        node_id: &str,
        ttl_secs: i64,
        artifacts: Vec<String>,
        config_digest: String,
        manifest_digest: String,
    ) -> Result<UploadSession, UploadError> {
        let layer_artifacts = LayerArtifacts {
            allowed: artifacts,
            totals: HashMap::new(),
            done: HashSet::new(),
            config_digest,
            manifest_digest,
        };
        Ok(self.insert_session(project_id, image_id, node_id, ttl_secs, Some(layer_artifacts)))
    }

    fn insert_session(
        &self,
        project_id: &str,
        image_id: &str,
        node_id: &str,
        ttl_secs: i64,
        layer_artifacts: Option<LayerArtifacts>,
    ) -> UploadSession {
        let now = chrono::Utc::now().timestamp();
        // 32 random bytes → hex (64 chars). Opaque, unforgeable, URL-safe.
        let token_bytes: [u8; 32] = rand::random();
        let token = hex::encode(token_bytes);
        let ttl_secs = ttl_secs.max(60);
        let session = UploadSession {
            staging: token_dir_name(project_id, image_id, &token),
            token: token.clone(),
            project_id: project_id.to_string(),
            image_id: image_id.to_string(),
            node_id: node_id.to_string(),
            received: HashSet::new(),
            total: None,
            committed: false,
            created_at: now,
            expires_at: now + ttl_secs,
            ttl_secs,
            payload_sha256: None,
            layer_artifacts,
        };
        self.sessions.insert(token, session.clone());
        session
    }

    /// Tie the session to the content the client is about to send, so it picks up chunks
    /// an earlier attempt at the same content left behind. Does nothing without a hash
    /// (older clients) or once bound.
    pub fn bind_payload(
        &self,
        token: &str,
        payload_sha256: Option<&str>,
        total: Option<u64>,
    ) -> Result<(), UploadError> {
        let mut s = self.live_mut(token)?;
        if let Some(hash) = payload_sha256 {
            if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(UploadError::Invalid(format!("{PAYLOAD_HASH_HEADER} is not a hex SHA-256")));
            }
            match s.payload_sha256.as_deref() {
                Some(bound) if bound == hash => {}
                None if s.received.is_empty() => {
                    s.staging = payload_dir_name(&s.project_id, &s.image_id, hash, self.chunk_size);
                    s.received = scan_received(&self.staging_root.join(&s.staging))?;
                    s.payload_sha256 = Some(hash.to_string());
                }
                _ => return Err(UploadError::Invalid("this upload already started with other content".into())),
            }
        }
        if total.is_some() {
            s.total = total;
        }
        Ok(())
    }

    /// Node the session's image goes to (`local` = this machine).
    pub fn node_id(&self, token: &str) -> Result<String, UploadError> {
        Ok(self.live(token)?.node_id.clone())
    }

    /// Whether the session is layer-mode.
    pub fn session_is_layered(&self, token: &str) -> Result<bool, UploadError> {
        let s = self.live(token)?;
        Ok(s.layer_artifacts.is_some())
    }

    fn layer_session_dir(&self, s: &UploadSession) -> PathBuf {
        self.staging_root.join(s.layers_dir_name())
    }

    fn layer_blobstore_dir(&self, s: &UploadSession) -> PathBuf {
        self.layer_session_dir(s).join("blobs")
    }

    fn artifact_chunks_dir(&self, s: &UploadSession, digest: &str) -> PathBuf {
        self.layer_session_dir(s).join(digest_slug(digest))
    }

    fn require_artifact<'a>(&self, s: &'a UploadSession, digest: &str) -> Result<&'a LayerArtifacts, UploadError> {
        let la = s
            .layer_artifacts
            .as_ref()
            .ok_or_else(|| UploadError::Other(anyhow::anyhow!("not a layer upload session")))?;
        if !la.allowed.iter().any(|a| a == digest) {
            return Err(UploadError::Other(anyhow::anyhow!("artifact '{digest}' is not part of this upload")));
        }
        Ok(la)
    }

    /// Chunk status for one artifact of a layer-mode session.
    pub fn layer_status(&self, token: &str, digest: &str) -> Result<(HashSet<u64>, Option<u64>, i64), UploadError> {
        let s = self.live(token)?;
        let la = self.require_artifact(&s, digest)?;
        let dir = self.artifact_chunks_dir(&s, digest);
        let received = scan_received(&dir)?;
        Ok((received, la.totals.get(digest).copied(), s.expires_at))
    }

    /// Write one chunk of one artifact. Idempotent.
    pub async fn write_layer_chunk(
        &self,
        token: &str,
        digest: &str,
        index: u64,
        total: Option<u64>,
        bytes: Bytes,
    ) -> Result<(HashSet<u64>, Option<u64>), UploadError> {
        let dir = {
            let s = self.live(token)?;
            self.require_artifact(&s, digest)?;
            self.artifact_chunks_dir(&s, digest)
        };
        write_chunk_file(&dir, index, &bytes).await?;
        let mut s = self.live_mut(token)?;
        s.touch();
        if let Some(t) = total
            && let Some(la) = s.layer_artifacts.as_mut()
        {
            la.totals.insert(digest.to_string(), t);
        }
        let received = scan_received(&dir)?;
        let total_out = s.layer_artifacts.as_ref().and_then(|la| la.totals.get(digest).copied());
        Ok((received, total_out))
    }

    /// Validate that all chunks of one artifact are present; the handler then verifies
    /// and stores it, then calls [`Self::mark_artifact_done`].
    pub fn prepare_layer_commit(&self, token: &str, digest: &str) -> Result<PreparedLayerArtifact, UploadError> {
        let s = self.live(token)?.clone();
        let la = self.require_artifact(&s, digest)?;
        let total = la
            .totals
            .get(digest)
            .copied()
            .ok_or_else(|| UploadError::Other(anyhow::anyhow!("total chunk count unknown; send X-Total-Chunks")))?;
        let chunks_dir = self.artifact_chunks_dir(&s, digest);
        let received = scan_received(&chunks_dir)?;
        let missing: Vec<u64> = (0..total).filter(|i| !received.contains(i)).collect();
        if !missing.is_empty() {
            return Err(UploadError::MissingChunks(format!("{missing:?}")));
        }
        Ok(PreparedLayerArtifact {
            chunks_dir,
            total,
            digest: digest.to_string(),
            compressed: la.is_compressed(digest),
            blobstore: self.layer_blobstore_dir(&s),
        })
    }

    pub fn mark_artifact_done(&self, token: &str, digest: &str) {
        if let Some(mut s) = self.sessions.get_mut(token)
            && let Some(la) = s.layer_artifacts.as_mut()
        {
            la.done.insert(digest.to_string());
        }
    }

    /// Validate that every artifact of the layer session was finalized.
    pub fn prepare_layers_commit(&self, token: &str) -> Result<PreparedLayersCommit, UploadError> {
        let s = self.touched(token)?;
        let la = s
            .layer_artifacts
            .clone()
            .ok_or_else(|| UploadError::Other(anyhow::anyhow!("not a layer upload session")))?;
        let pending: Vec<&String> = la.allowed.iter().filter(|a| !la.done.contains(*a)).collect();
        if !pending.is_empty() {
            return Err(UploadError::Other(anyhow::anyhow!("artifacts not finalized: {pending:?}")));
        }
        Ok(PreparedLayersCommit {
            blobstore: self.layer_blobstore_dir(&s),
            artifacts: la.allowed,
            config_digest: la.config_digest,
            manifest_digest: la.manifest_digest,
            project_id: s.project_id,
            image_id: s.image_id,
            node_id: s.node_id,
        })
    }

    /// The bundle to unpack before a layer commit; `None` when the session is not
    /// layer-mode or its artifacts came one by one.
    fn prepare_bundle(&self, token: &str) -> Result<Option<PreparedBundle>, UploadError> {
        let s = self.touched(token)?;
        let Some(artifacts) = s.layer_artifacts.clone().filter(|_| !s.received.is_empty()) else {
            return Ok(None);
        };
        let total = complete_total(&s)?;
        Ok(Some(PreparedBundle {
            chunks_dir: self.staging_root.join(&s.staging),
            total,
            artifacts,
            blobstore: self.layer_blobstore_dir(&s),
        }))
    }

    /// Path of a verified artifact blob (`<session>-layers/blobs/<hex>`).
    pub fn session_blob_path(&self, token: &str, digest: &str) -> Result<PathBuf, UploadError> {
        let s = self.live(token)?;
        Ok(self.layer_blobstore_dir(&s).join(digest_slug(digest)))
    }

    /// Look up a session and enforce validity (exists, not expired, not committed).
    fn live(&self, token: &str) -> Result<dashmap::mapref::one::Ref<'_, String, UploadSession>, UploadError> {
        let s = self.sessions.get(token).ok_or(UploadError::NotFound)?;
        if s.committed {
            return Err(UploadError::AlreadyCommitted);
        }
        if s.is_expired(chrono::Utc::now().timestamp()) {
            return Err(UploadError::Expired);
        }
        Ok(s)
    }

    /// Mutable variant of [`Self::live`] for in-place updates without removing the entry.
    fn live_mut(&self, token: &str) -> Result<dashmap::mapref::one::RefMut<'_, String, UploadSession>, UploadError> {
        let s = self.sessions.get_mut(token).ok_or(UploadError::NotFound)?;
        if s.committed {
            return Err(UploadError::AlreadyCommitted);
        }
        if s.is_expired(chrono::Utc::now().timestamp()) {
            return Err(UploadError::Expired);
        }
        Ok(s)
    }

    /// Extend a live session and return a copy of it.
    fn touched(&self, token: &str) -> Result<UploadSession, UploadError> {
        let mut s = self.live_mut(token)?;
        s.touch();
        Ok(s.clone())
    }

    pub fn status(&self, token: &str) -> Result<(HashSet<u64>, Option<u64>, i64), UploadError> {
        let s = self.live(token)?;
        Ok((s.received.clone(), s.total, s.expires_at))
    }

    /// Record a chunk: persist bytes to disk and update the session. Idempotent —
    /// re-uploading an index overwrites the file and is a no-op on the set.
    pub async fn write_chunk(
        &self,
        token: &str,
        index: u64,
        total: Option<u64>,
        bytes: Bytes,
    ) -> Result<(HashSet<u64>, Option<u64>), UploadError> {
        // Validate first so we don't write bytes for an invalid session.
        let dir = {
            let s = self.live(token)?;
            self.staging_root.join(&s.staging)
        };
        write_chunk_file(&dir, index, &bytes).await?;
        // Re-acquire and update totals in place.
        let mut s = self.live_mut(token)?;
        s.touch();
        if let Some(t) = total {
            s.total = Some(t);
        }
        s.received.insert(index);
        let received = s.received.clone();
        let total = s.total;
        Ok((received, total))
    }

    /// Validate that every chunk `0..total` is present; returns everything the
    /// caller needs to load/stream + route the commit. Does not mark committed
    /// (the caller does, after a successful load/stream).
    pub fn prepare_commit(&self, token: &str) -> Result<PreparedCommit, UploadError> {
        let s = self.touched(token)?;
        let total = complete_total(&s)?;
        Ok(PreparedCommit {
            dir: self.staging_root.join(&s.staging),
            total,
            project_id: s.project_id,
            image_id: s.image_id,
            node_id: s.node_id,
        })
    }

    pub fn mark_committed(&self, token: &str) {
        if let Some(mut s) = self.sessions.get_mut(token) {
            s.committed = true;
        }
    }

    /// Remove a session and its staging (best-effort). Called after a successful commit:
    /// the content is loaded, so the chunks go even if an abandoned earlier attempt at
    /// the same content still points at them.
    pub async fn purge(&self, token: &str) {
        if let Some((_, s)) = self.sessions.remove(token) {
            self.drop_chunks(&s.staging).await;
            if s.layer_artifacts.is_some() {
                let _ = tokio::fs::remove_dir_all(self.layer_session_dir(&s)).await;
            }
        }
    }

    /// Delete a chunk staging dir and forget its chunks in every session using it.
    async fn drop_chunks(&self, staging: &str) {
        for mut s in self.sessions.iter_mut().filter(|s| s.staging == staging) {
            s.received.clear();
        }
        let _ = tokio::fs::remove_dir_all(self.staging_root.join(staging)).await;
    }

    /// After a failed commit: free the unpacked blobs of a bundle, and discard staged
    /// chunks that do not match the payload hash, since a rerun would resume from them
    /// and fail the same way. Intact chunks stay. Returns whether they were discarded.
    pub async fn clean_failed_commit(&self, token: &str) -> bool {
        let Some(s) = self.sessions.get(token).map(|s| s.clone()) else {
            return false;
        };
        if s.layer_artifacts.is_some() && !s.received.is_empty() {
            let _ = tokio::fs::remove_dir_all(self.layer_session_dir(&s)).await;
        }
        // An incomplete upload has nothing to check yet, only chunks still to come.
        let (Some(expected), Ok(total)) = (s.payload_sha256.clone(), complete_total(&s)) else {
            return false;
        };
        let dir = self.staging_root.join(&s.staging);
        let actual = tokio::task::spawn_blocking(move || crate::image_layout::hash_chunks(&dir, total)).await;
        if matches!(actual, Ok(Ok(hash)) if hash == expected) {
            return false;
        }
        tracing::warn!(project = %s.project_id, image = %s.image_id, "staged upload does not match its hash; discarded");
        self.drop_chunks(&s.staging).await;
        true
    }

    /// Evict expired sessions, then sweep staging dirs no live session uses. Intended
    /// to be called periodically from a background task.
    pub async fn gc(&self) {
        let now = chrono::Utc::now().timestamp();
        self.sessions.retain(|_, s| !s.is_expired(now));
        if let Ok(mut entries) = tokio::fs::read_dir(&self.staging_root).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                // Checked per entry: a session may start while the sweep is running.
                if let Some(name) = entry.file_name().to_str()
                    && name != "blobs"
                    && !self.sessions.iter().any(|s| s.staging == name || s.layers_dir_name() == name)
                {
                    let _ = tokio::fs::remove_dir_all(entry.path()).await;
                }
            }
        }
    }
}

/// The session's chunk count, once every chunk `0..total` is staged.
fn complete_total(s: &UploadSession) -> Result<u64, UploadError> {
    let total =
        s.total.ok_or_else(|| UploadError::Other(anyhow::anyhow!("total chunk count unknown; send X-Total-Chunks")))?;
    let missing: Vec<u64> = (0..total).filter(|i| !s.received.contains(i)).collect();
    if !missing.is_empty() {
        return Err(UploadError::MissingChunks(format!("{missing:?}")));
    }
    Ok(total)
}

/// Filename-safe `project-image` prefix, bounded so a full dir name fits a path segment.
fn dir_prefix(project_id: &str, image_id: &str) -> String {
    format!("{project_id}-{image_id}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .take(120)
        .collect()
}

/// Staging dir of one session's own chunks.
fn token_dir_name(project_id: &str, image_id: &str, token: &str) -> String {
    format!("{}-{}", dir_prefix(project_id, image_id), token.get(..32).unwrap_or(token))
}

/// Staging dir shared by every attempt at sending the same content in the same chunk size.
fn payload_dir_name(project_id: &str, image_id: &str, sha256: &str, chunk_size: u64) -> String {
    format!("{}-{sha256}-{chunk_size}", dir_prefix(project_id, image_id))
}

/// Write a chunk so that only a complete one ever has its final name.
async fn write_chunk_file(dir: &Path, index: u64, bytes: &[u8]) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(format!(".tmp-{:016x}", rand::random::<u64>()));
    let res = async {
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, chunk_file(dir, index)).await
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}

/// Path- and filename-safe form of an artifact digest (`sha256:<hex>` → `<hex>`).
fn digest_slug(digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

/// Path of chunk `index` inside a staging dir.
pub fn chunk_file(dir: &Path, index: u64) -> PathBuf {
    dir.join(format!("{:08}", index))
}

/// Byte stream over a file, for `load_image` (assembled image tars).
pub fn file_stream(
    path: PathBuf,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + Unpin + 'static {
    Box::pin(async_stream::stream! {
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(e) => {
                yield Err(e);
                return;
            }
        };
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => yield Ok(Bytes::copy_from_slice(&buf[..n])),
                Err(e) => {
                    yield Err(e);
                    break;
                }
            }
        }
    })
}

/// Scan a staging dir for chunk files present, returning their indices.
fn scan_received(dir: &Path) -> Result<HashSet<u64>, UploadError> {
    let mut set = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Ok(index) = name.parse::<u64>()
            {
                set.insert(index);
            }
        }
    }
    Ok(set)
}

/// Build a byte stream that yields the chunks `0..total` in order, reading each
/// chunk file sequentially. Used to feed `DockerManager::load_image` (local/direct)
/// or to wrap as a `reqwest::Body` for relay streaming — one implementation, both uses.
///
/// Boxed + pinned so it is `Unpin` (required by `load_image`).
pub fn chunk_stream(
    dir: PathBuf,
    total: u64,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + Unpin + 'static {
    Box::pin(async_stream::stream! {
        for index in 0..total {
            let path = chunk_file(&dir, index);
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(f) => f,
                Err(e) => {
                    yield Err(e);
                    break;
                }
            };
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => yield Ok(Bytes::copy_from_slice(&buf[..n])),
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                }
            }
        }
    })
}

/// Load concatenated chunks `0..total` from staging into local Docker and resolve
/// the resulting image id. Used for local-node and direct-to-agent commits.
pub async fn load_staged(docker: &DockerManager, dir: PathBuf, total: u64, image_id: &str) -> anyhow::Result<String> {
    let stream = chunk_stream(dir, total);
    docker.load_image(stream).await?;
    docker.inspect_image_id(image_id).await
}

/// Commit a session into local Docker: unpack its bundle if it sent one, then load the
/// image. Used for local-node and direct-to-agent uploads; the caller purges on success.
pub async fn commit_to_docker(
    store: &UploadStore,
    docker: &DockerManager,
    token: &str,
) -> Result<UploadCommitResponse, ApiError> {
    let mut timings = CommitTimings::default();
    let image_id = if store.session_is_layered(token)? {
        if let Some(bundle) = store.prepare_bundle(token)? {
            let started = std::time::Instant::now();
            let digests = bundle.artifacts.allowed.clone();
            tokio::task::spawn_blocking(move || {
                crate::image_layout::unpack_upload_bundle(
                    &bundle.chunks_dir,
                    bundle.total,
                    &bundle.artifacts.allowed,
                    &bundle.artifacts.config_digest,
                    &bundle.artifacts.manifest_digest,
                    &bundle.blobstore,
                )
            })
            .await
            .map_err(|e| ApiError::internal(format!("bundle unpack task failed: {e}")))?
            .map_err(|e| ApiError::bad_request(format!("bundle verification failed: {e}")))?;
            for digest in &digests {
                store.mark_artifact_done(token, digest);
            }
            timings.unpack_ms = elapsed_ms(started);
        }
        load_layers(docker, &store.prepare_layers_commit(token)?, &mut timings).await?
    } else {
        let prep = store.prepare_commit(token)?;
        let started = std::time::Instant::now();
        let id = load_staged(docker, prep.dir, prep.total, &prep.image_id)
            .await
            .map_err(|e| ApiError::internal(format!("image load failed: {e}")))?;
        timings.load_ms = elapsed_ms(started);
        id
    };
    Ok(UploadCommitResponse { image_id, timings })
}

/// Put the image tar together and load it. The containerd store can reuse the layers it already
/// has; the older store needs them in the tar, so they are exported from Docker first.
async fn load_layers(
    docker: &DockerManager,
    prep: &PreparedLayersCommit,
    timings: &mut CommitTimings,
) -> Result<String, ApiError> {
    let missing = crate::image_layout::missing_layer_diff_ids(&prep.blobstore, &prep.manifest_digest)
        .map_err(|e| ApiError::bad_request(format!("image manifest unreadable: {e}")))?;
    let mut loaded = None;
    if !missing.is_empty() && docker.uses_containerd_store().await {
        let tar_path = rebuild_tar(prep, timings).await?;
        let started = std::time::Instant::now();
        let res = docker.load_without_known_layers(&tar_path, &prep.config_digest).await;
        let _ = tokio::fs::remove_file(&tar_path).await;
        timings.load_ms += elapsed_ms(started);
        loaded = res.unwrap_or_else(|e| {
            tracing::debug!(error = %e, "load without the known layers failed; exporting them");
            None
        });
    }

    let resolved = match loaded {
        Some(id) => id,
        None => {
            let started = std::time::Instant::now();
            docker
                .hydrate_layers_to_blobstore(&prep.blobstore, &prep.manifest_digest)
                .await
                .map_err(|e| ApiError::internal(format!("layer hydration failed: {e}")))?;
            timings.export_ms = elapsed_ms(started);

            let tar_path = rebuild_tar(prep, timings).await?;
            let started = std::time::Instant::now();
            let res = docker.load_partial_image(&tar_path, &prep.config_digest).await;
            let _ = tokio::fs::remove_file(&tar_path).await;
            timings.load_ms += elapsed_ms(started);
            res.map_err(|e| ApiError::internal(format!("image load failed: {e}")))?
        }
    };
    // Partial tars load untagged; move the service tag onto the new build so
    // project-delete image cleanup and `docker images` reflect the live image.
    if !prep.image_id.is_empty()
        && !prep.image_id.starts_with("sha256:")
        && let Err(e) = docker.tag_image(&resolved, &prep.image_id).await
    {
        tracing::warn!(image = %prep.image_id, error = %e, "layered commit: service tag not updated");
    }
    Ok(resolved)
}

/// Pack what the session's blob store holds of the image into a tar for `docker load`.
async fn rebuild_tar(prep: &PreparedLayersCommit, timings: &mut CommitTimings) -> Result<PathBuf, ApiError> {
    let started = std::time::Instant::now();
    let tar_path = prep.blobstore.join(format!("load-{:016x}.tar", rand::random::<u64>()));
    let blobstore = prep.blobstore.clone();
    let manifest_digest = prep.manifest_digest.clone();
    let out = tar_path.clone();
    tokio::task::spawn_blocking(move || {
        crate::image_layout::write_partial_image_tar(&blobstore, &manifest_digest, &out)
    })
    .await
    .map_err(|e| ApiError::internal(format!("assemble task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("image assemble failed: {e}")))?;
    timings.rebuild_ms += elapsed_ms(started);
    Ok(tar_path)
}

/// Finish a commit: drop the session's staging on success, clean up after a failure.
pub async fn finish_commit(
    store: &UploadStore,
    token: &str,
    result: Result<UploadCommitResponse, ApiError>,
) -> Result<UploadCommitResponse, ApiError> {
    match result {
        Ok(done) => {
            store.mark_committed(token);
            store.purge(token).await;
            tracing::info!(image = %done.image_id, timings = ?done.timings, "image upload committed");
            Ok(done)
        }
        Err(e) => {
            store.clean_failed_commit(token).await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> UploadStore {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("l8b-upload-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        UploadStore::new(&dir, 1024).unwrap()
    }

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn resumes_only_the_same_payload_in_the_same_chunk_size() {
        let store = temp_store();
        let s1 = store.mint("proj", "l8b/proj-web", "node1", 60).unwrap();
        store.bind_payload(&s1.token, Some(HASH_A), Some(3)).unwrap();
        store.write_chunk(&s1.token, 0, Some(3), Bytes::from_static(&[1; 5])).await.unwrap();
        store.write_chunk(&s1.token, 2, Some(3), Bytes::from_static(&[2; 5])).await.unwrap();

        // Same content: picks up both chunks, and the total is known from the start.
        let s2 = store.mint("proj", "l8b/proj-web", "node1", 60).unwrap();
        assert_ne!(s1.token, s2.token, "re-mint should issue a fresh token");
        store.bind_payload(&s2.token, Some(HASH_A), Some(3)).unwrap();
        let (received, total, _) = store.status(&s2.token).unwrap();
        assert_eq!((received, total), ([0, 2].into_iter().collect::<HashSet<_>>(), Some(3)));

        // New build of the same image: nothing carried over.
        let s3 = store.mint("proj", "l8b/proj-web", "node1", 60).unwrap();
        store.bind_payload(&s3.token, Some(HASH_B), Some(3)).unwrap();
        assert!(store.status(&s3.token).unwrap().0.is_empty());

        // Older clients name no payload and never see anyone else's chunks.
        let s4 = store.mint("proj", "l8b/proj-web", "node1", 60).unwrap();
        store.bind_payload(&s4.token, None, Some(3)).unwrap();
        assert!(store.status(&s4.token).unwrap().0.is_empty());

        // Same content cut into other sizes (a server update between attempts).
        let other = UploadStore::new(&store.staging_root, 2048).unwrap();
        let s5 = other.mint("proj", "l8b/proj-web", "node1", 60).unwrap();
        other.bind_payload(&s5.token, Some(HASH_A), Some(2)).unwrap();
        assert!(other.status(&s5.token).unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn payload_hash_is_validated_and_fixed_per_session() {
        let store = temp_store();
        let s = store.mint("p", "img", "n", 60).unwrap();
        for bad in ["", "../../etc", &HASH_A[1..], &HASH_A.to_uppercase()] {
            assert!(matches!(store.bind_payload(&s.token, Some(bad), None), Err(UploadError::Invalid(_))), "{bad}");
        }
        store.bind_payload(&s.token, Some(HASH_A), None).unwrap();
        store.bind_payload(&s.token, Some(HASH_A), None).unwrap();
        assert!(matches!(store.bind_payload(&s.token, Some(HASH_B), None), Err(UploadError::Invalid(_))));
    }

    #[tokio::test]
    async fn chunks_extend_the_expiry_up_to_the_cap() {
        let store = temp_store();
        let s = store.mint("p", "img", "n", 600).unwrap();
        // Nearly expired, as after a long upload.
        let now = chrono::Utc::now().timestamp();
        store.sessions.get_mut(&s.token).unwrap().expires_at = now + 5;
        store.write_chunk(&s.token, 0, Some(2), Bytes::from_static(b"x")).await.unwrap();
        assert!(store.status(&s.token).unwrap().2 >= now + 600);

        let created = now - MAX_SESSION_SECS + 30;
        {
            let mut s = store.sessions.get_mut(&s.token).unwrap();
            s.created_at = created;
            s.expires_at = now + 5;
        }
        store.write_chunk(&s.token, 1, Some(2), Bytes::from_static(b"x")).await.unwrap();
        assert_eq!(store.status(&s.token).unwrap().2, created + MAX_SESSION_SECS);
    }

    #[tokio::test]
    async fn gc_keeps_staging_a_live_session_shares_with_an_expired_one() {
        let store = temp_store();
        let old = store.mint("p", "img", "n", 60).unwrap();
        store.bind_payload(&old.token, Some(HASH_A), Some(2)).unwrap();
        store.write_chunk(&old.token, 0, Some(2), Bytes::from_static(b"x")).await.unwrap();
        let new = store.mint("p", "img", "n", 60).unwrap();
        store.bind_payload(&new.token, Some(HASH_A), Some(2)).unwrap();
        let dir = store.staging_root.join(&store.sessions.get(&new.token).unwrap().staging);

        store.sessions.get_mut(&old.token).unwrap().expires_at = 0;
        store.gc().await;
        assert!(matches!(store.status(&old.token), Err(UploadError::NotFound)));
        assert!(chunk_file(&dir, 0).exists(), "live session still needs it");

        store.sessions.get_mut(&new.token).unwrap().expires_at = 0;
        store.gc().await;
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn failed_commit_discards_only_damaged_chunks() {
        use sha2::Digest;
        let store = temp_store();
        let good = hex::encode(sha2::Sha256::digest(b"abcd"));
        let s = store.mint("p", "img", "n", 60).unwrap();
        store.bind_payload(&s.token, Some(&good), Some(2)).unwrap();
        store.write_chunk(&s.token, 0, Some(2), Bytes::from_static(b"ab")).await.unwrap();
        assert!(!store.clean_failed_commit(&s.token).await, "an early commit keeps what arrived");
        store.write_chunk(&s.token, 1, Some(2), Bytes::from_static(b"cd")).await.unwrap();
        assert!(!store.clean_failed_commit(&s.token).await, "intact chunks stay for a rerun");
        assert_eq!(store.status(&s.token).unwrap().0.len(), 2);

        store.write_chunk(&s.token, 1, Some(2), Bytes::from_static(b"cX")).await.unwrap();
        assert!(store.clean_failed_commit(&s.token).await);
        assert!(store.status(&s.token).unwrap().0.is_empty(), "a rerun sends everything again");
    }

    #[tokio::test]
    async fn bundle_is_unpacked_and_verified() {
        use sha2::Digest;
        let store = temp_store();
        let digest = |b: &[u8]| format!("sha256:{}", hex::encode(sha2::Sha256::digest(b)));
        let src = store.staging_root.with_extension("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = src.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        // `raw` is uncompressed on the client's Docker, `kept` is stored there gzipped.
        let (raw, kept) = (vec![7u8; 5000], vec![8u8; 5000]);
        let (raw_gz, kept_gz) = (src.join("raw.gz"), src.join("kept.gz"));
        crate::image_layout::gzip_file(&file("raw", &raw), &raw_gz).unwrap();
        crate::image_layout::gzip_file(&file("kept", &kept), &kept_gz).unwrap();
        let kept_blob = std::fs::read(&kept_gz).unwrap();
        let config = serde_json::json!({ "rootfs": { "diff_ids": [digest(&raw), digest(&kept)] } }).to_string();
        let manifest = serde_json::json!({
                "schemaVersion": 2, "mediaType": crate::image_layout::MEDIA_TYPE_MANIFEST,
                "config": { "mediaType": crate::image_layout::MEDIA_TYPE_CONFIG, "digest": digest(config.as_bytes()), "size": 1 },
                "layers": [
                    { "mediaType": crate::image_layout::MEDIA_TYPE_LAYER_TAR, "digest": digest(&raw), "size": 5000 },
                    { "mediaType": crate::image_layout::MEDIA_TYPE_LAYER_TAR_GZIP, "digest": digest(&kept_blob), "size": 1 },
                ],
            })
            .to_string()
            .into_bytes();
        let config = config.into_bytes();
        let files = vec![
            (digest(&raw), raw_gz),
            (digest(&kept), kept_gz),
            (digest(&config), file("config", &config)),
            (digest(&manifest), file("manifest", &manifest)),
        ];
        let allowed: Vec<String> = files.iter().map(|(d, _)| d.clone()).collect();

        let unpack = async |files: &[(String, PathBuf)]| -> anyhow::Result<PathBuf> {
            let bundle = src.join("bundle.tar");
            crate::image_layout::write_upload_bundle(files, &bundle)?;
            let bytes = std::fs::read(&bundle)?;
            let hash = crate::image_layout::hash_file(&bundle)?;
            let s = store.mint_layers("p", "img", "local", 60, allowed.clone(), digest(&config), digest(&manifest))?;
            let chunks: Vec<&[u8]> = bytes.chunks(1024).collect();
            store.bind_payload(&s.token, Some(&hash), Some(chunks.len() as u64))?;
            for (i, chunk) in chunks.iter().enumerate() {
                store.write_chunk(&s.token, i as u64, None, Bytes::copy_from_slice(chunk)).await?;
            }
            let prep = store.prepare_bundle(&s.token)?.expect("bundle session");
            let blobs = prep.blobstore.clone();
            crate::image_layout::unpack_upload_bundle(
                &prep.chunks_dir,
                prep.total,
                &allowed,
                &digest(&config),
                &digest(&manifest),
                &blobs,
            )?;
            Ok(blobs)
        };

        let blobs = unpack(&files).await.unwrap();
        let stored = |digest: &str| std::fs::read(blobs.join(digest_slug(digest))).ok();
        assert_eq!(stored(&digest(&raw)).unwrap(), raw, "stored decompressed");
        assert_eq!(stored(&digest(&kept_blob)).unwrap(), kept_blob, "stored as the manifest names it");
        assert!(stored(&digest(&kept)).is_none());
        assert_eq!(stored(&digest(&config)).unwrap(), config);
        let missing = crate::image_layout::missing_layer_diff_ids(&blobs, &digest(&manifest)).unwrap();
        assert!(missing.is_empty(), "both forms count as present");

        let err = unpack(&files[1..]).await.unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");

        let mut wrong = files.clone();
        crate::image_layout::gzip_file(&file("other", b"tampered"), &src.join("other.gz")).unwrap();
        wrong[0].1 = src.join("other.gz");
        let err = unpack(&wrong).await.unwrap_err();
        assert!(err.to_string().contains("digest mismatch"), "{err}");

        let mut extra = files.clone();
        extra.push((digest(b"extra"), file("extra", b"extra")));
        let err = unpack(&extra).await.unwrap_err();
        assert!(err.to_string().contains("unexpected entry"), "{err}");
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn chunk_write_is_idempotent() {
        let store = temp_store();
        let s = store.mint("p", "img", "n", 60).unwrap();
        store.write_chunk(&s.token, 1, Some(4), Bytes::from_static(&[9; 7])).await.unwrap();
        // Overwriting the same index is a no-op on the received set.
        store.write_chunk(&s.token, 1, Some(4), Bytes::from_static(&[9; 7])).await.unwrap();
        let (received, total, _) = store.status(&s.token).unwrap();
        assert_eq!(received.len(), 1);
        assert!(received.contains(&1));
        assert_eq!(total, Some(4));
    }

    #[tokio::test]
    async fn prepare_commit_rejects_when_chunks_missing() {
        let store = temp_store();
        let s = store.mint("p", "img", "n", 60).unwrap();
        store.write_chunk(&s.token, 0, Some(3), Bytes::from_static(&[0; 3])).await.unwrap();
        store.write_chunk(&s.token, 2, Some(3), Bytes::from_static(&[0; 3])).await.unwrap();
        let err = store.prepare_commit(&s.token).unwrap_err();
        assert!(matches!(err, UploadError::MissingChunks(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn prepare_commit_succeeds_when_complete() {
        let store = temp_store();
        let s = store.mint("p", "img", "local", 60).unwrap();
        for i in 0..3 {
            store.write_chunk(&s.token, i, Some(3), Bytes::from(vec![i as u8 + 1; 4])).await.unwrap();
        }
        let prep = store.prepare_commit(&s.token).unwrap();
        assert_eq!(prep.total, 3);
        assert_eq!(prep.node_id, "local");
    }

    #[test]
    fn unknown_and_committed_tokens_rejected() {
        let store = temp_store();
        assert!(matches!(store.status("nope").unwrap_err(), UploadError::NotFound));

        let s = store.mint("p", "img", "n", 60).unwrap();
        store.mark_committed(&s.token);
        assert!(matches!(store.status(&s.token).unwrap_err(), UploadError::AlreadyCommitted));
    }

    #[tokio::test]
    async fn purge_removes_staging() {
        let store = temp_store();
        let s = store.mint("p", "img", "n", 60).unwrap();
        store.write_chunk(&s.token, 0, Some(1), Bytes::from_static(&[1; 3])).await.unwrap();
        let dir = store.staging_root.join(&s.staging);
        assert!(dir.exists());
        store.purge(&s.token).await;
        assert!(!dir.exists());
        assert!(store.status(&s.token).is_err());
    }

    #[tokio::test]
    async fn layer_session_round_trip_and_blob_store() {
        use flate2::write::GzEncoder;
        use sha2::Digest;
        use std::io::Write;

        let store = temp_store();
        let layer = b"layer-tar-bytes".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&layer)));
        let config = b"{\"rootfs\":{}}".to_vec();
        let config_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&config)));
        let session = store
            .mint_layers(
                "proj",
                "img",
                "local",
                60,
                vec![layer_digest.clone(), config_digest.clone()],
                config_digest.clone(),
                "sha256:man".into(),
            )
            .unwrap();
        assert!(store.session_is_layered(&session.token).unwrap());

        // Layer artifacts travel gzip-compressed; config/manifest blobs are raw.
        let mut enc = GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&layer).unwrap();
        let gz = enc.finish().unwrap();
        let (received, total) =
            store.write_layer_chunk(&session.token, &layer_digest, 0, Some(1), Bytes::from(gz)).await.unwrap();
        assert_eq!(received, [0].into_iter().collect::<HashSet<_>>());
        assert_eq!(total, Some(1));
        store.write_layer_chunk(&session.token, &config_digest, 0, Some(1), Bytes::from(config.clone())).await.unwrap();

        let prep = store.prepare_layer_commit(&session.token, &layer_digest).unwrap();
        assert!(prep.compressed);
        crate::image_layout::verify_store_artifact_sync(
            &prep.chunks_dir,
            prep.total,
            &prep.digest,
            prep.compressed,
            &prep.blobstore,
        )
        .unwrap();
        store.mark_artifact_done(&session.token, &layer_digest);
        let blob_file = store.session_blob_path(&session.token, &layer_digest).unwrap();
        assert_eq!(std::fs::read(&blob_file).unwrap(), layer, "layer stored decompressed");

        let prep2 = store.prepare_layer_commit(&session.token, &config_digest).unwrap();
        assert!(!prep2.compressed);
        crate::image_layout::verify_store_artifact_sync(
            &prep2.chunks_dir,
            prep2.total,
            &prep2.digest,
            prep2.compressed,
            &prep2.blobstore,
        )
        .unwrap();

        // Image commit needs every artifact finalized.
        assert!(store.prepare_layers_commit(&session.token).is_err());
        store.mark_artifact_done(&session.token, &config_digest);
        let commit = store.prepare_layers_commit(&session.token).unwrap();
        assert_eq!(commit.manifest_digest, "sha256:man");
        assert_eq!(commit.artifacts.len(), 2);

        // Artifacts not in the session are refused.
        assert!(store.layer_status(&session.token, "sha256:nope").is_err());

        store.purge(&session.token).await;
        assert!(!blob_file.exists());
    }

    #[test]
    fn verify_artifact_rejects_digest_mismatch() {
        let dir = std::env::temp_dir().join(format!("l8b-verify-test-{}", rand::random::<u64>()));
        let chunks = dir.join("chunks");
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::write(crate::upload::chunk_file(&chunks, 0), b"not the right bytes").unwrap();
        let err = crate::image_layout::verify_store_artifact_sync(
            &chunks,
            1,
            &format!("sha256:{}", "0".repeat(64)),
            false,
            &dir.join("blobs"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("digest mismatch"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
