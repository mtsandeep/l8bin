//! Import projects from export bundles.
//!
//! Bundles arrive two ways: uploaded straight through the dashboard (raw
//! streamed body) or scp'd into the server's imports folder and referenced by
//! file name — no dashboard needed (`curl POST /imports` works). Import
//! supports a new id (auto-suffixed on collision), re-scopes volumes to the
//! new namespace, and starts the project when asked. The archive keeps the
//! ORIGINAL id; all renaming happens here, on the importing master.

use std::path::PathBuf;
use std::pin::Pin;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use bytes::Bytes;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;
use crate::copy_engine::{self, NodeRef};
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::ApiError;
use litebin_common::export::{bundle, manifest};
use litebin_common::types::{DeployType, Node, ProjectStatus};

use super::exports::valid_file_name;
use crate::routes::manage::handlers::start_project;

type ByteStream = Pin<Box<dyn Stream<Item = Bytes> + Send>>;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ImportArchiveSummary {
    pub file: String,
    pub size_bytes: u64,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ImportBundleRequest {
    /// Where the bundle lives: already in the imports folder (scp'd), or
    /// uploaded there via POST /imports/upload.
    pub file: String,
    /// New project id; defaults to the archive's original id. Auto-suffixed when taken.
    pub new_id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// Defaults to `local`.
    #[serde(default = "default_local")]
    pub target_node_id: String,
    /// Apply .env from the bundle (no-op when the bundle was exported without it).
    #[serde(default = "default_true")]
    pub include_env: bool,
    /// Restore volume data (volume config is always applied).
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub start_after_import: bool,
    #[serde(default)]
    pub delete_after_import: bool,
}

fn default_true() -> bool {
    true
}

fn default_local() -> String {
    "local".to_string()
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UploadQuery {
    pub name: Option<String>,
}

/// Resolve a request file name to a path inside the imports folder, or None
/// when the name is unsafe.
pub(crate) fn import_path(name: &str) -> Option<PathBuf> {
    if !valid_file_name(name) {
        return None;
    }
    let dir = copy_engine::imports_dir();
    let path = dir.join(name);
    match std::path::Path::new(&path).canonicalize() {
        Ok(p) => p.starts_with(dir.canonicalize().ok()?).then_some(p),
        // File may not exist yet (upload target) — the parent must resolve inside the dir.
        Err(_) => {
            let parent = path.parent()?;
            let parent_ok =
                parent.canonicalize().ok().zip(dir.canonicalize().ok()).is_some_and(|(p, d)| p.starts_with(d));
            parent_ok.then_some(path)
        }
    }
}

#[utoipa::path(
    get,
    path = "/imports",
    description = "List export bundles waiting in the server's imports folder.",
    responses((status = 200, body = serde_json::Value)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn list_import_archives(State(state): State<AppState>) -> impl IntoResponse {
    let mut archives: Vec<ImportArchiveSummary> = Vec::new();
    let dir = copy_engine::imports_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_file_name(&name)
                || !(name.ends_with(".l8b.tar.gz") || name.ends_with(".tar.gz") || name.ends_with(".tar"))
            {
                continue;
            }
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                let manifest = bundle::read_manifest(&entry.path()).await.ok();
                archives.push(ImportArchiveSummary {
                    file: name,
                    size_bytes: meta.len(),
                    created_at: meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                    project_id: manifest.as_ref().map(|m| m.project.id.clone()),
                    project_name: manifest.as_ref().and_then(|m| m.project.name.clone()),
                    architecture: manifest.as_ref().and_then(|m| m.source.architecture.clone()),
                });
            }
        }
    }
    archives.sort_by_key(|archive| std::cmp::Reverse(archive.created_at));
    let folder_path = state.docker.host_bind_source("/app/data/imports").await;
    (StatusCode::OK, Json(json!({ "archives": archives, "folder_path": folder_path })))
}

/// DELETE /imports/{file} — remove a bundle from the imports folder.
#[utoipa::path(
    delete,
    path = "/imports/{file}",
    description = "Delete a bundle from the imports folder.",
    params(("file" = String, Path, description = "Bundle file name")),
    responses((status = 204), (status = 404)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn delete_import_archive(
    State(_state): State<AppState>,
    Path(file): Path<String>,
) -> Result<StatusCode, ApiError> {
    let Some(path) = import_path(&file) else {
        return Err(ApiError::not_found("no such import archive"));
    };
    tokio::fs::remove_file(&path).await.map_err(|_| ApiError::not_found("no such import archive"))?;
    Ok(StatusCode::NO_CONTENT)
}

// POST /imports/upload?name=foo.l8b.tar.gz — raw streamed body into the
// imports folder. Giant bundles should go via scp instead.
#[utoipa::path(
    post,
    path = "/imports/upload",
    description = "Upload an export bundle into the imports folder (streamed raw body). For very large bundles, scp into the imports folder instead.",
    params(("name" = Option<String>, Query, description = "Destination file name")),
    responses((status = 200, body = serde_json::Value), (status = 400)),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn upload_import_archive(
    State(_state): State<AppState>,
    Query(q): Query<UploadQuery>,
    body: axum::body::Body,
) -> Result<Json<serde_json::Value>, ApiError> {
    let raw = q.name.unwrap_or_else(|| format!("upload-{}.l8b.tar.gz", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let Some(path) = import_path(&sanitized) else {
        return Err(ApiError::bad_request("invalid file name"));
    };
    let mut part = path.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);

    use futures_util::StreamExt;
    use tokio_util::io::StreamReader;
    let stream = body.into_data_stream().map(|c| c.map_err(std::io::Error::other));
    let mut reader = StreamReader::new(stream);
    let mut file =
        tokio::fs::File::create(&part).await.map_err(|e| ApiError::internal(format!("upload failed: {e}")))?;
    if let Err(e) = tokio::io::copy(&mut reader, &mut file).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(ApiError::internal(format!("upload failed: {e}")));
    }
    drop(file);
    if let Err(e) = tokio::fs::rename(&part, &path).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(ApiError::internal(format!("upload failed: {e}")));
    }

    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(sanitized);
    Ok(Json(json!({ "file": name })))
}

#[utoipa::path(
    post,
    path = "/imports",
    request_body = ImportBundleRequest,
    description = "Import a project from an export bundle in the imports folder: validate the manifest, allocate a fresh id (auto-suffix on collision), re-scope volumes, restore files/volumes/images, and start. Works via curl without the dashboard.",
    responses(
        (status = 202, description = "Import started in background", body = serde_json::Value),
        (status = 400, description = "Bad bundle, invalid id, or arch mismatch with embedded images"),
        (status = 404, description = "Bundle or target node not found"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn import_bundle(
    State(state): State<AppState>,
    Json(payload): Json<ImportBundleRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let Some(path) = import_path(&payload.file) else {
        return Err(ApiError::bad_request("invalid bundle file name"));
    };
    if !path.exists() {
        return Err(ApiError::not_found(format!("bundle '{}' not found in imports folder", payload.file)));
    }

    let m = bundle::read_manifest(&path)
        .await
        .map_err(|e| ApiError::bad_request(format!("not a LiteBin export bundle: {e}")))?;
    if m.version > manifest::MANIFEST_VERSION {
        return Err(ApiError::bad_request(format!(
            "bundle was exported by a newer LiteBin (manifest v{}) — upgrade first",
            m.version
        )));
    }

    let mut warnings = validate_import_target(&state, &m, &payload.target_node_id).await?;
    let target_ref =
        if payload.target_node_id == "local" { NodeRef::Local } else { NodeRef::Agent(payload.target_node_id.clone()) };
    let name = payload.name.clone().or_else(|| m.project.name.clone());
    let description = payload.description.clone().or_else(|| m.project.description.clone());
    let new_id = allocate_and_insert_import(
        &state,
        &m,
        payload.new_id.as_deref(),
        name.as_deref(),
        description.as_deref(),
        &payload.target_node_id,
        &mut warnings,
    )
    .await?;

    let job = ImportJob {
        bundle_path: path.clone(),
        old_id: m.project.id.clone(),
        new_id: new_id.clone(),
        target: target_ref,
        include_env: payload.include_env && m.flags.include_env,
        include_volumes: payload.include_volumes,
        start_after: payload.start_after_import,
    };
    let state_bg = state.clone();
    let new_id_bg = new_id.clone();
    let delete_after = payload.delete_after_import;
    tokio::spawn(async move {
        let result = run_import(&state_bg, &job).await;
        if delete_after && result.is_ok() {
            let _ = tokio::fs::remove_file(&job.bundle_path).await;
        }
        if let Err(e) = result {
            tracing::error!(project = %new_id_bg, error = %e, "import failed");
            crate::routes::deploy::logs::push_deploy_log(&state_bg, &new_id_bg, &format!("import failed: {e}"));
            let _ = status::transition(
                &state_bg.db,
                &new_id_bg,
                ProjectStatus::Error,
                &ProjectUpdateFields::default(),
                None,
            )
            .await;
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "project_id": new_id,
            "status": "importing",
            "warnings": warnings,
        })),
    ))
}

pub(crate) async fn validate_import_target(
    state: &AppState,
    m: &manifest::ExportManifest,
    target_node_id: &str,
) -> Result<Vec<String>, ApiError> {
    if target_node_id != "local" {
        match sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
            .bind(target_node_id)
            .fetch_optional(&state.db)
            .await?
        {
            Some(n) if n.status == litebin_common::types::NodeStatus::Online => {}
            Some(n) => return Err(ApiError::bad_request(format!("target node '{}' is not online", n.id))),
            None => return Err(ApiError::not_found(format!("target node '{target_node_id}' not found"))),
        }
    }
    let target_ref =
        if target_node_id == "local" { NodeRef::Local } else { NodeRef::Agent(target_node_id.to_string()) };
    let mut warnings = Vec::new();
    let target_arch = target_ref.architecture(state).await;
    match (&m.source.architecture, &target_arch) {
        (Some(a), Some(b)) if a != b => {
            if m.images.iter().any(|i| i.included) {
                return Err(ApiError::bad_request(format!(
                    "source and target architectures differ ({a} vs {b}) and the bundle has uploaded images — \
                     redeploy from source on the target node instead"
                )));
            }
            warnings
                .push("source and target architectures differ — registry images must be multi-arch to start".into());
        }
        _ => {}
    }
    for img in m.images.iter().filter(|i| !i.included) {
        match &target_ref {
            NodeRef::Local => {
                let present = state.docker.inspect_image_id(&img.r#ref).await.is_ok();
                if !present {
                    return Err(ApiError::bad_request(format!(
                        "uploaded image {}… is not in the bundle and not present on the target node",
                        &img.r#ref[..img.r#ref.len().min(19)]
                    )));
                }
            }
            NodeRef::Agent(_) => warnings.push(format!(
                "uploaded image {}… is not in the bundle — it must already exist on the target node",
                &img.r#ref[..img.r#ref.len().min(19)]
            )),
        }
    }
    Ok(warnings)
}

pub(crate) async fn allocate_and_insert_import(
    state: &AppState,
    m: &manifest::ExportManifest,
    requested: Option<&str>,
    name: Option<&str>,
    description: Option<&str>,
    target_node_id: &str,
    warnings: &mut Vec<String>,
) -> Result<String, ApiError> {
    let reserved = [state.platform.dashboard_subdomain(), state.platform.poke_subdomain()];
    let base = m.project.id.clone();
    let mut requested = requested.map(str::to_string);
    let mut alloc = None;
    for _ in 0..3 {
        let candidate = copy_engine::allocate_project_id(&state.db, &reserved, requested.as_deref(), &base)
            .await
            .map_err(|e| ApiError::conflict(e.to_string()))?;
        if candidate.suffixed {
            let original = requested.clone().unwrap_or_else(|| base.clone());
            warnings.push(format!(
                "project id '{original}' is already used by another project, so this import was created as '{}'",
                candidate.id
            ));
        }
        match insert_from_manifest(state, m, &candidate.id, name, description, target_node_id, warnings).await {
            Ok(()) => {
                alloc = Some(candidate);
                break;
            }
            Err(e) => {
                let raced = e
                    .root_cause()
                    .downcast_ref::<sqlx::Error>()
                    .map(crate::validation::is_unique_constraint)
                    .unwrap_or(false);
                if !raced {
                    return Err(ApiError::internal(format!("db insert: {e}")));
                }
                requested = Some(candidate.id);
            }
        }
    }
    let Some(alloc) = alloc else {
        return Err(ApiError::conflict("id kept colliding — retry the import"));
    };
    let extra_caps: Vec<&str> = m.capabilities.iter().map(|s| s.as_str()).filter(|c| *c != "raw-ports").collect();
    if !extra_caps.is_empty() {
        warnings.push(format!("capabilities included: {}", extra_caps.join(", ")));
    }
    if m.project.allow_raw_ports {
        warnings.push("raw ports enabled — this project binds host ports on its node".into());
    }
    Ok(alloc.id)
}

pub(crate) async fn insert_from_manifest(
    state: &AppState,
    m: &manifest::ExportManifest,
    new_id: &str,
    name: Option<&str>,
    description: Option<&str>,
    target_node_id: &str,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    // Attribute to the first user (manage tokens have no user; single-master
    // installs are effectively single-owner).
    let user_id: String = sqlx::query_scalar("SELECT id FROM users ORDER BY created_at LIMIT 1")
        .fetch_optional(&state.db)
        .await?
        .unwrap_or_else(|| "system".to_string());

    // The custom domain travels with the bundle (user-owned DNS — re-point it
    // at this master); skip when another project already claims it here.
    let custom_domain = match m.project.custom_domain.as_deref() {
        Some(d) if !d.is_empty() => {
            let claimed: Option<String> =
                sqlx::query_scalar("SELECT id FROM projects WHERE custom_domain = ? AND id != ?")
                    .bind(d)
                    .bind(new_id)
                    .fetch_optional(&state.db)
                    .await?;
            if claimed.is_some() {
                warnings.push(format!("custom domain '{d}' is already claimed by another project; skipped"));
                None
            } else {
                Some(d.to_string())
            }
        }
        _ => None,
    };

    let deploy_type = match m.project.deploy_type.as_deref() {
        Some("compose") => DeployType::Compose,
        _ => DeployType::Image,
    };
    let now = chrono::Utc::now().timestamp();
    let node_id_for_db = if target_node_id == "local" { None } else { Some(target_node_id) };

    sqlx::query(
        "INSERT INTO projects (id, user_id, name, description, is_background, image, internal_port, \
         status, node_id, cmd, memory_limit_mb, cpu_limit, auto_stop_enabled, auto_stop_timeout_mins, \
         auto_start_enabled, allow_raw_ports, allow_docker_access, volumes, deploy_type, custom_domain, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id)
    .bind(user_id)
    .bind(name)
    .bind(description)
    .bind(m.project.is_background)
    .bind(&m.project.image)
    .bind(m.project.internal_port)
    .bind(ProjectStatus::Importing)
    .bind(node_id_for_db)
    .bind(&m.project.cmd)
    .bind(m.project.memory_limit_mb)
    .bind(m.project.cpu_limit)
    .bind(m.project.auto_stop_enabled)
    .bind(m.project.auto_stop_timeout_mins)
    .bind(m.project.auto_start_enabled)
    .bind(m.project.allow_raw_ports)
    .bind(m.project.allow_docker_access)
    .bind(&m.project.volumes)
    .bind(deploy_type)
    .bind(custom_domain)
    .bind(now)
    .bind(now)
    .execute(&state.db)
    .await?;

    for svc in &m.services {
        sqlx::query(
            "INSERT INTO project_services (project_id, service_name, image, port, cmd, is_public, depends_on, \
             memory_limit_mb, cpu_limit, status, is_oneshot) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'stopped', ?)",
        )
        .bind(new_id)
        .bind(&svc.service_name)
        .bind(&svc.image)
        .bind(svc.port)
        .bind(&svc.cmd)
        .bind(svc.is_public)
        .bind(&svc.depends_on)
        .bind(svc.memory_limit_mb)
        .bind(svc.cpu_limit)
        .bind(svc.is_oneshot)
        .execute(&state.db)
        .await?;
    }

    for cap in &m.capabilities {
        sqlx::query("INSERT OR IGNORE INTO project_capabilities (project_id, capability, granted_at) VALUES (?, ?, ?)")
            .bind(new_id)
            .bind(cap)
            .bind(chrono::Utc::now().timestamp())
            .execute(&state.db)
            .await?;
    }

    for vol in &m.volumes {
        sqlx::query(
            "INSERT INTO project_volumes (project_id, service_name, volume_name, container_path) VALUES (?, ?, ?, ?)",
        )
        .bind(new_id)
        .bind(&vol.service_name)
        .bind(litebin_common::types::rescope_volume(&vol.scoped_name, &m.project.id, new_id))
        .bind(&vol.container_path)
        .execute(&state.db)
        .await?;
    }

    // Path routes copy as-is; alias subdomains claimed unless already taken.
    for r in &m.routes {
        if r.route_type == "alias"
            && let Some(sub) = r.subdomain.as_deref()
        {
            let alias_taken: Option<String> = sqlx::query_scalar(
                "SELECT subdomain FROM project_routes WHERE route_type = 'alias' AND subdomain = ? LIMIT 1",
            )
            .bind(sub)
            .fetch_optional(&state.db)
            .await?;
            let project_taken: Option<String> =
                sqlx::query_scalar("SELECT id FROM projects WHERE id = ?").bind(sub).fetch_optional(&state.db).await?;
            if alias_taken.is_some() || project_taken.is_some() {
                warnings.push(format!("subdomain alias '{sub}' is already used by another project, so it was skipped"));
                continue;
            }
        }
        sqlx::query(
            "INSERT INTO project_routes (id, project_id, route_type, path, subdomain, upstream, priority, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(new_id)
        .bind(&r.route_type)
        .bind(&r.path)
        .bind(&r.subdomain)
        .bind(&r.upstream)
        .bind(r.priority)
        .bind(now)
        .execute(&state.db)
        .await?;
    }
    Ok(())
}

async fn restore_import_tree(
    state: &AppState,
    job: &ImportJob,
    extract_root: &std::path::Path,
    tmp: &std::path::Path,
) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let (manifest, footer) = bundle::extract_flat_bundle(&job.bundle_path, extract_root).await?;
    if manifest.version != manifest::MANIFEST_VERSION {
        anyhow::bail!("unsupported archive manifest v{} (expected v{})", manifest.version, manifest::MANIFEST_VERSION);
    }

    let project_dir = extract_root.join(litebin_common::export::staging::PROJECT_DIR);
    filter_project_env(&project_dir, job.include_env)?;
    let project_spool = tmp.join(format!("import-project-{}.tar", uuid::Uuid::new_v4().simple()));
    litebin_common::export::tree::pack_tree_tar(&project_dir, &job.new_id, &project_spool)?;
    let tar = file_stream(&project_spool);
    let transfer_result = copy_engine::import_project_dir(state, &job.target, &job.new_id, tar, tmp).await;
    let _ = tokio::fs::remove_file(&project_spool).await;
    transfer_result?;
    logs(state, &job.new_id, "project files restored");

    if job.include_volumes {
        for payload in footer.payloads.iter().filter(|p| p.kind == "volume") {
            let Some(scoped) = payload.name.strip_prefix("volumes/") else {
                anyhow::bail!("invalid volume payload name '{}'", payload.name);
            };
            let dir_rel = payload.dir.as_deref().unwrap_or_default();
            let source = extract_root.join(dir_rel);
            let spool = tmp.join(format!("import-volume-{}.tar", uuid::Uuid::new_v4().simple()));
            litebin_common::export::tree::pack_tree_tar(&source, "volume", &spool)?;
            let to = litebin_common::types::rescope_volume(scoped, &job.old_id, &job.new_id);
            let tar = file_stream(&spool);
            let res = job.target.transfer_in(state, &litebin_common::docker::TransferKind::Volume(to), tar).await;
            let _ = tokio::fs::remove_file(&spool).await;
            res?;
            logs(state, &job.new_id, &format!("volume '{scoped}' restored"));
        }
    }

    if let Some(images_root) = manifest_images_root(extract_root, &manifest) {
        for image in manifest.images.iter().filter(|i| i.included) {
            let Some(digest) = image.manifest_digest.as_deref() else {
                anyhow::bail!("included image {} has no manifest digest", image.r#ref);
            };
            let spool = tmp.join(format!("import-image-{}.tar", uuid::Uuid::new_v4().simple()));
            copy_engine::oci::write_image_bundle_tar(&images_root, digest, &spool)?;
            let tar = file_stream(&spool);
            let res = copy_engine::load_image_and_repoint(state, &job.target, &image.r#ref, tar, &job.new_id).await;
            let _ = tokio::fs::remove_file(&spool).await;
            res?;
            logs(state, &job.new_id, "uploaded image restored");
        }
    }
    Ok(())
}

fn manifest_images_root(extract_root: &std::path::Path, manifest: &manifest::ExportManifest) -> Option<PathBuf> {
    let root = extract_root.join(litebin_common::export::staging::IMAGES_DIR);
    (manifest.images.iter().any(|i| i.included) && root.is_dir()).then_some(root)
}

fn filter_project_env(project_dir: &std::path::Path, include_env: bool) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(project_dir) else { return Ok(()) };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".env.l8bin" || (!include_env && name.starts_with(".env")) {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

fn file_stream(path: &std::path::Path) -> ByteStream {
    use futures_util::StreamExt;
    let path = path.to_path_buf();
    let stream = futures_util::stream::once(async move {
        match tokio::fs::File::open(&path).await {
            Ok(f) => Box::pin(tokio_util::io::ReaderStream::with_capacity(f, 1024 * 1024))
                as Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>,
            // A failed open yields an empty stream; the transfer call surfaces the real error.
            Err(_) => Box::pin(tokio_util::io::ReaderStream::new(tokio::io::empty())),
        }
    })
    .flatten()
    .map(|c| c.unwrap_or_default());
    Box::pin(stream)
}

/// Everything the background import task needs, bundled for run_import.
struct ImportJob {
    bundle_path: PathBuf,
    old_id: String,
    new_id: String,
    target: NodeRef,
    include_env: bool,
    include_volumes: bool,
    start_after: bool,
}

async fn run_import(state: &AppState, job: &ImportJob) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let tmp = copy_engine::spool_dir(state);
    let extract_root = tmp.join(format!("import-{}", uuid::Uuid::new_v4().simple()));
    logs(state, &job.new_id, &format!("importing from flat archive (originally '{}')", job.old_id));
    let result = restore_import_tree(state, job, &extract_root, &tmp).await;
    let _ = tokio::fs::remove_dir_all(&extract_root).await;
    result?;

    let missing_caps = crate::capabilities::missing_for_start(&state.db, &job.new_id).await.unwrap_or_default();
    if !missing_caps.is_empty() {
        status::transition(&state.db, &job.new_id, ProjectStatus::Unconfigured, &ProjectUpdateFields::default(), None)
            .await?;
        let names: Vec<&str> = missing_caps.iter().map(|m| m.info.id.as_str()).collect();
        logs(
            state,
            &job.new_id,
            &format!("import staged — grant {} in Settings → Capabilities, then start the project", names.join(", ")),
        );
        logs(state, &job.new_id, "import complete");
        return Ok(());
    }

    status::transition(&state.db, &job.new_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None).await?;
    if job.start_after {
        logs(state, &job.new_id, "starting");
        match start_project(axum::extract::State(state.clone()), axum::extract::Path(job.new_id.to_string())).await {
            Ok(_) => logs(state, &job.new_id, "started"),
            Err(e) if e.status() == StatusCode::FORBIDDEN => {
                status::transition(
                    &state.db,
                    &job.new_id,
                    ProjectStatus::Unconfigured,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await?;
                logs(state, &job.new_id, e.message());
            }
            Err(e) => anyhow::bail!("start failed ({}): {}", e.status(), e.message()),
        }
    }

    if job.target != NodeRef::Local {
        crate::cloudflare_router::push_project_meta_to_agent(
            job.target.node_id(),
            &state.db,
            &state.node_clients,
            &state.config,
        )
        .await;
    }
    let _ = state.route_sync_tx.send(());
    logs(state, &job.new_id, "import complete");
    Ok(())
}
