use serde::{Deserialize, Serialize};

use litebin_common::agent_api::ImageRefRepoint;
use litebin_common::docker::RusticCapturedImage;
use litebin_common::export::manifest::ExportManifest;

use super::default_true;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupSource {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupProject {
    pub id: String,
    pub name: Option<String>,
    pub node_id: String,
    /// `local`, `agent`, or `legacy` (no direct Rustic backup runner).
    pub runner: String,
    pub sources: Vec<BackupSource>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RestoreStatusResponse {
    pub project_id: String,
    pub state: String,
    pub project_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupProjectsResponse {
    pub projects: Vec<BackupProject>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupNodesResponse {
    pub nodes: Vec<BackupNode>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupNode {
    pub id: String,
    pub name: String,
    pub status: String,
    pub architecture: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AgentTokenRequest {
    pub project_ids: Vec<String>,
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub allow_import: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentTokenResponse {
    pub token: String,
    pub expires_at: i64,
    /// Base URL the external tool calls with the token (agent Caddy `/__l8b_backup`).
    pub endpoint: String,
    /// PEM of the CA that signed the agent certificate.
    pub ca_cert_pem: String,
    /// True when the agent confirmed the token is import-scoped.
    #[serde(default)]
    pub allow_import: bool,
    /// True when the agent confirmed the token may replace an existing project.
    #[serde(default)]
    pub allow_replace: bool,
    /// True when the agent confirmed staged-upload-only access.
    #[serde(default)]
    pub allow_stage: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportPrepareRequest {
    pub manifest: ExportManifest,
    pub target_node_id: String,
    pub new_id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DirectImportPrepareResponse {
    pub project_id: String,
    pub old_project_id: String,
    pub target_node_id: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportAgentTokenRequest {
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportFinalizeRequest {
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub image_repoints: Vec<ImageRefRepoint>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DirectImportFinalizeResponse {
    pub project_id: String,
    pub status: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportFailRequest {
    pub error: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreRequest {
    pub file: String,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub delete_after_restore: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestorePrepareRequest {
    pub manifest: ExportManifest,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreAgentTokenRequest {
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreFinalizeRequest {
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub image_repoints: Vec<ImageRefRepoint>,
    /// Restore the bundle's project configuration (routes/services/settings/compose) into the target.
    #[serde(default)]
    pub include_config: bool,
    /// Bundle manifest; required when `include_config` is true.
    #[serde(default)]
    pub manifest: Option<ExportManifest>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreFailRequest {
    pub error: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct StagedRestoreCreateRequest {
    /// `replace_existing`; other modes are not staged yet.
    pub mode: String,
    pub manifest: ExportManifest,
    pub manifest_sha256: String,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
    #[serde(default = "default_true")]
    pub start_after: bool,
    pub bundle_size: u64,
    pub bundle_sha256: String,
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StagedRestoreUpload {
    pub token: String,
    pub endpoint: String,
    pub ca_cert_pem: String,
    pub expires_at: i64,
    pub allow_stage: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StagedRestoreSessionResponse {
    pub session_id: String,
    pub state: String,
    pub project_id: String,
    pub project_status: String,
    pub target_node_id: String,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload: Option<StagedRestoreUpload>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct StagedRestoreUploadCompleteRequest {
    pub stage_job_id: String,
    pub stage_status_token: String,
    pub bundle_sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LocalBackupRequest {
    pub project_id: String,
    pub repository: String,
    pub password: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub initialize_repo: bool,
    /// Include top-level project `.env*` files (default true).
    #[serde(default = "default_true")]
    pub include_env: bool,
    /// Uploaded (`sha256:`) images to capture into a companion snapshot.
    #[serde(default)]
    pub image_refs: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LocalBackupResponse {
    pub snapshot_id: String,
    pub data_added_packed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images_snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub captured_images: Vec<RusticCapturedImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured_new: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_reused: Option<usize>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LocalBackupJobStartResponse {
    pub job_id: String,
    pub status_token: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LocalBackupJobStatus {
    pub job_id: String,
    pub status: String,
    pub snapshot_id: Option<String>,
    pub data_added_packed: Option<u64>,
    pub images_snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captured_images: Vec<RusticCapturedImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_new: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_reused: Option<usize>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}
