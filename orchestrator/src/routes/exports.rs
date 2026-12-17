//! Export bundle folder management: list, download, delete, and job status.
//!
//! Bundles land in the exports folder (`data/exports`, host-bind mounted in
//! prod) so they can be scp'd off the box as well as downloaded. Filenames
//! are strictly validated — no separators, no `..` — and canonicalized inside
//! the folder before any filesystem touch.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::copy_engine::{self, export_dir, tree};
use litebin_common::error::ApiError;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportJob {
    pub id: String,
    pub project_id: String,
    /// `running` | `completed` | `failed`.
    pub status: String,
    pub error: Option<String>,
    /// Bundle file name inside the exports folder (set on completion when a tar was packed).
    pub artifact: Option<String>,
    /// Export directory name inside the exports folder (set on completion when a directory was kept).
    pub directory: Option<String>,
    pub size_bytes: Option<u64>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportSummary {
    pub file: String,
    /// `"tar"` for a bundle file, `"dir"` for an export directory.
    pub kind: String,
    pub size_bytes: u64,
    pub created_at: i64,
}

/// A file name is safe when it is a single path component of allowed chars.
pub(crate) fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        && !name.contains("..")
}

/// Resolve a request file name to a path inside the exports folder, or None
/// when the name is unsafe.
fn export_path(name: &str) -> Option<std::path::PathBuf> {
    if !valid_file_name(name) {
        return None;
    }
    let path = copy_engine::exports_dir().join(name);
    // Belt-and-suspenders: canonical form must stay inside the folder.
    match std::path::Path::new(&path).canonicalize() {
        Ok(p) => p.starts_with(copy_engine::exports_dir().canonicalize().ok()?).then_some(p),
        Err(_) => None,
    }
}

/// Resolve a committed export directory (has `LAST_OK`) by name.
fn committed_export_dir(name: &str) -> Option<PathBuf> {
    let path = export_path(name)?;
    if !path.is_dir() || !path.join(export_dir::LAST_OK).is_file() {
        return None;
    }
    Some(path)
}

/// Reject absolute paths, `..`, platform prefixes, and backslashes.
fn safe_relative_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let path = std::path::Path::new(raw);
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        let std::path::Component::Normal(part) = component else {
            return None;
        };
        let text = part.to_str()?;
        if text.is_empty() || text.contains('\\') {
            return None;
        }
        out.push(part);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

#[cfg(unix)]
fn mode_bits(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_bits(meta: &std::fs::Metadata) -> u32 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

/// OCI blobs are named by their digest; skip reading them to hash.
fn content_digest(rel: &str, full: &std::path::Path) -> anyhow::Result<String> {
    if let Some(hex) = rel.strip_prefix("images/blobs/sha256/")
        && hex.len() == 64
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Ok(hex.to_string());
    }
    tree::file_sha256(full)
}

fn walk_export_dir(dir: &std::path::Path, rel_prefix: &str, entries: &mut Vec<ExportDirEntry>) -> anyhow::Result<()> {
    let mut names: Vec<(std::ffi::OsString, String)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            anyhow::bail!("non-UTF-8 file name in export directory");
        };
        let name_str = name_str.to_string();
        names.push((name, name_str));
    }
    names.sort_by(|a, b| a.1.cmp(&b.1));
    for (name_os, name) in names {
        let full = dir.join(&name_os);
        let rel = if rel_prefix.is_empty() { name } else { format!("{rel_prefix}/{name}") };
        let meta = std::fs::symlink_metadata(&full)?;
        let mode = mode_bits(&meta);
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&full)?;
            let Some(target_str) = target.to_str() else {
                anyhow::bail!("non-UTF-8 symlink target in export directory");
            };
            entries.push(ExportDirEntry {
                path: rel,
                kind: "symlink".into(),
                size: 0,
                mode,
                sha256: None,
                target: Some(target_str.to_string()),
            });
        } else if meta.is_dir() {
            entries.push(ExportDirEntry {
                path: rel.clone(),
                kind: "dir".into(),
                size: 0,
                mode,
                sha256: None,
                target: None,
            });
            walk_export_dir(&full, &rel, entries)?;
        } else if meta.is_file() {
            let digest = content_digest(&rel, &full)?;
            entries.push(ExportDirEntry {
                path: rel,
                kind: "file".into(),
                size: meta.len(),
                mode,
                sha256: Some(digest),
                target: None,
            });
        }
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/exports",
    description = "List export bundles and complete export directories in the server's exports folder.",
    responses((status = 200, body = ExportListResponse)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn list_exports(State(state): State<AppState>) -> impl IntoResponse {
    let mut exports: Vec<ExportSummary> = Vec::new();
    let dir = copy_engine::exports_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let modified = |path: &std::path::Path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            };
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                // Only committed directories are listed; staging/old names start with '.'.
                let marker = entry.path().join(export_dir::LAST_OK);
                if !valid_file_name(&name) || !marker.exists() {
                    continue;
                }
                exports.push(ExportSummary {
                    file: name,
                    kind: "dir".into(),
                    size_bytes: tree::dir_size(&entry.path()),
                    created_at: modified(&marker),
                });
                continue;
            }
            if !name.ends_with(".l8b.tar.gz") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                exports.push(ExportSummary {
                    file: name,
                    kind: "tar".into(),
                    size_bytes: meta.len(),
                    created_at: modified(&entry.path()),
                });
            }
        }
    }
    exports.sort_by_key(|export| std::cmp::Reverse(export.created_at));
    let folder_path = state.docker.host_bind_source("/app/data/exports").await;
    (StatusCode::OK, Json(serde_json::json!({ "exports": exports, "folder_path": folder_path })))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ExportListResponse {
    pub exports: Vec<ExportSummary>,
    /// Host-side path of the exports folder (resolved from this container's
    /// bind mounts); null when it can't be detected (bare-metal/dev).
    pub folder_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportDirEntry {
    /// Path relative to the export directory, `/`-separated.
    pub path: String,
    /// `"file"` | `"dir"` | `"symlink"`.
    pub kind: String,
    pub size: u64,
    /// Permission bits.
    pub mode: u32,
    /// File content sha256 hex; null for dirs and symlinks.
    pub sha256: Option<String>,
    /// Symlink target; null for files and dirs.
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportDirListing {
    pub directory: String,
    /// Sorted by path.
    pub entries: Vec<ExportDirEntry>,
}

#[derive(Deserialize)]
pub struct ExportDirFileQuery {
    pub path: String,
}

#[utoipa::path(
    get,
    path = "/exports/dirs/{dir}",
    description = "List files and content hashes for a committed export directory.",
    params(("dir" = String, Path, description = "Export directory name")),
    responses(
        (status = 200, body = ExportDirListing),
        (status = 404, description = "Not found"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn export_dir_listing(
    State(_state): State<AppState>,
    Path(dir): Path<String>,
) -> Result<Json<ExportDirListing>, ApiError> {
    let Some(root) = committed_export_dir(&dir) else {
        return Err(ApiError::not_found("no such export directory"));
    };
    let listing = tokio::task::spawn_blocking(move || -> anyhow::Result<ExportDirListing> {
        let mut entries = Vec::new();
        walk_export_dir(&root, "", &mut entries)?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(ExportDirListing { directory: dir, entries })
    })
    .await
    .map_err(|e| ApiError::internal(format!("listing task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("failed to list export directory: {e}")))?;
    Ok(Json(listing))
}

#[utoipa::path(
    get,
    path = "/exports/dirs/{dir}/file",
    description = "Stream one regular file from a committed export directory.",
    params(
        ("dir" = String, Path, description = "Export directory name"),
        ("path" = String, Query, description = "File path relative to the directory"),
    ),
    responses(
        (status = 200, description = "File bytes", content_type = "application/octet-stream"),
        (status = 400, description = "Invalid or non-regular file path"),
        (status = 404, description = "Not found"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn export_dir_file(
    State(_state): State<AppState>,
    Path(dir): Path<String>,
    Query(query): Query<ExportDirFileQuery>,
) -> Result<Response, ApiError> {
    let Some(root) = committed_export_dir(&dir) else {
        return Err(ApiError::not_found("no such export directory"));
    };
    let Some(rel) = safe_relative_path(&query.path) else {
        return Err(ApiError::bad_request("invalid file path"));
    };
    let joined = root.join(&rel);
    let Ok(meta) = std::fs::symlink_metadata(&joined) else {
        return Err(ApiError::not_found("no such file"));
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ApiError::bad_request("path is not a regular file"));
    }
    let Ok(canonical) = joined.canonicalize() else {
        return Err(ApiError::not_found("no such file"));
    };
    if !canonical.starts_with(&root) {
        return Err(ApiError::bad_request("path escapes the export directory"));
    }
    let Ok(file) = tokio::fs::File::open(&canonical).await else {
        return Err(ApiError::not_found("no such file"));
    };
    let len = file.metadata().await.map_err(|e| ApiError::internal(format!("failed to stat export file: {e}")))?.len();
    let stream = ReaderStream::with_capacity(file, 1024 * 1024);
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_LENGTH, len.into());
    Ok((StatusCode::OK, headers, axum::body::Body::from_stream(stream)).into_response())
}

#[utoipa::path(
    get,
    path = "/exports/{file}",
    description = "Download an export bundle (streamed gzip tar).",
    params(("file" = String, Path, description = "Bundle file name")),
    responses(
        (status = 200, description = "Bundle bytes", content_type = "application/gzip"),
        (status = 404, description = "Not found"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn download_export(State(_state): State<AppState>, Path(file): Path<String>) -> Result<Response, ApiError> {
    let Some(path) = export_path(&file) else {
        return Err(ApiError::not_found("no such export"));
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return Err(ApiError::not_found("no such export"));
    };
    if meta.is_dir() {
        return Err(ApiError::bad_request("directory exports are read on disk — download is for bundles only"));
    }
    let Ok(f) = tokio::fs::File::open(&path).await else {
        return Err(ApiError::not_found("no such export"));
    };
    let stream = ReaderStream::with_capacity(f, 1024 * 1024);
    let body = axum::body::Body::from_stream(stream);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/gzip"));
    // A file name with non-visible ASCII would be an invalid header value; send the
    // download without it rather than fail.
    if let Ok(disposition) = format!("attachment; filename=\"{file}\"").parse() {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }
    headers.insert(header::CONTENT_LENGTH, meta.len().into());
    Ok((StatusCode::OK, headers, body).into_response())
}

#[utoipa::path(
    delete,
    path = "/exports/{file}",
    description = "Delete an export bundle or export directory from the exports folder.",
    params(("file" = String, Path, description = "Bundle file or directory name")),
    responses((status = 204), (status = 404)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn delete_export(State(_state): State<AppState>, Path(file): Path<String>) -> Result<StatusCode, ApiError> {
    let Some(path) = export_path(&file) else {
        return Err(ApiError::not_found("no such export"));
    };
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Err(ApiError::not_found("no such export"));
    };
    if meta.is_dir() {
        tokio::fs::remove_dir_all(&path)
            .await
            .map_err(|e| ApiError::internal(format!("failed to delete export directory: {e}")))?;
    } else {
        std::fs::remove_file(&path).map_err(|_| ApiError::not_found("no such export"))?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/exports/jobs/{id}",
    description = "Poll an export job (started by POST /projects/{id}/export).",
    params(("id" = String, Path, description = "Job ID")),
    responses((status = 200, body = ExportJob), (status = 404)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn export_job_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ExportJob>, ApiError> {
    match state.export_jobs.get(&id) {
        Some(job) => Ok(Json(job.clone())),
        None => Err(ApiError::not_found("no such export job")),
    }
}

#[cfg(test)]
mod tests {
    use super::valid_file_name;

    #[test]
    fn rejects_traversal_and_unsafe_names() {
        assert!(valid_file_name("my-app-20260101-000000.l8b.tar.gz"));
        assert!(!valid_file_name("../etc/passwd"));
        assert!(!valid_file_name("a/b"));
        assert!(!valid_file_name(".."));
        assert!(!valid_file_name(""));
        assert!(!valid_file_name(".hidden"));
        assert!(!valid_file_name("weird..name"));
    }
}
