//! Shared copy engine — project payload movement with optional project-id rename.
//!
//! Migration moves a project under the same id (handlers/migrate.rs owns that
//! flow); duplication copies a project under a NEW id without touching the
//! source; export/import round-trip through a tar.gz bundle. All ride the same
//! `TransferKind` tar streams. The rename cascade (containers, network, volume
//! scope, subdomain) needs no content rewriting — every unique name derives
//! from the project id at run time.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::Stream;
use litebin_common::docker::TransferKind;
use litebin_common::types::scope_volume_source;
use tokio::sync::Semaphore;
use tokio_util::io::StreamReader;

use crate::AppState;

pub mod bundle;
pub mod export_dir;
pub mod ids;
pub mod manifest;
pub mod reroot;
pub mod tree;

/// OCI image layout helpers shared with the CLI.
pub use litebin_common::image_layout as oci;

pub use ids::allocate_project_id;

/// Image refs a project deploys from: service rows for compose projects,
/// the primary image otherwise. Uploaded (`sha256:`) refs are the ones that
/// must transfer; registry refs pull fresh on the target.
pub async fn project_image_refs(db: &sqlx::SqlitePool, project: &litebin_common::types::Project) -> Vec<String> {
    if project.deploy_type == Some(litebin_common::types::DeployType::Compose) {
        sqlx::query_scalar("SELECT image FROM project_services WHERE project_id = ? AND image IS NOT NULL")
            .bind(&project.id)
            .fetch_all(db)
            .await
            .unwrap_or_default()
    } else {
        project.image.clone().into_iter().collect()
    }
}

/// Grace period for a snapshot stop — the interactive stop allows 2s, too short for a database shutdown.
const SNAPSHOT_STOP_GRACE_SECS: i32 = 30;

/// A source stopped for a snapshot. Holds the project's operation lock so the
/// waker and starts cannot restart it while its volumes are read; drop it first.
pub struct StoppedSource {
    _operation_lock: tokio::sync::OwnedSemaphorePermit,
    /// Whether a running container was stopped — restart the source when set,
    /// whatever its recorded status.
    pub stopped_any: bool,
}

/// Stop a project on its node so volume tars are consistent — used by export
/// and the demo baseline before snapshotting. Containers stop; files and
/// volumes always stay.
pub async fn stop_on_source(state: &AppState, project_id: &str, node: &NodeRef) -> anyhow::Result<StoppedSource> {
    let semaphore =
        state.project_locks.entry(project_id.to_string()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let operation_lock =
        semaphore.acquire_owned().await.map_err(|_| anyhow::anyhow!("project lock closed for '{project_id}'"))?;

    let stopped_any = match node {
        NodeRef::Local => stop_local_source(state, project_id).await?,
        NodeRef::Agent(node_id) => {
            let agent = crate::nodes::client::AgentClient::resolve(state, node_id).await?;
            agent
                .stop_project(&litebin_common::agent_api::StopProjectRequest { project_id: project_id.to_string() })
                .await
                .map_err(|e| anyhow::anyhow!("source stop failed: {e}"))?;
            false
        }
    };
    Ok(StoppedSource { _operation_lock: operation_lock, stopped_any })
}

/// Graceful stop of this project's own containers, confirmed against the daemon.
async fn stop_local_source(state: &AppState, project_id: &str) -> anyhow::Result<bool> {
    let docker = &state.docker;

    // Dependents before dependencies, as stop_services does; containers the rows miss follow.
    let mut to_stop: Vec<String> = sqlx::query_scalar(
        "SELECT container_id FROM project_services WHERE project_id = ? AND container_id IS NOT NULL",
    )
    .bind(project_id)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .rev()
    .collect();
    for cid in docker.list_project_workload_containers(project_id).await? {
        if !to_stop.contains(&cid) {
            to_stop.push(cid);
        }
    }

    let mut stopped_any = false;
    for cid in &to_stop {
        if docker.is_container_running(cid).await.unwrap_or(false) {
            docker.stop_container_with_grace(cid, SNAPSHOT_STOP_GRACE_SECS).await?;
            stopped_any = true;
        }
    }

    // Sync rows and status through the normal stop path; its stops are no-ops now.
    if let Err(error) = crate::routes::manage::multi_service::stop_services(state, project_id, None).await {
        tracing::warn!(project = project_id, status = %error.status(), error = %error, "source stop: service status sync incomplete");
    }

    // Confirm against the daemon: the rows can be stale.
    let mut still_running = Vec::new();
    for cid in docker.list_project_workload_containers(project_id).await? {
        if docker.is_container_running(&cid).await.unwrap_or(false) {
            still_running.push(cid);
        }
    }
    if !still_running.is_empty() {
        anyhow::bail!("containers still running after stop: {}", still_running.join(", "));
    }
    Ok(stopped_any)
}

/// The exports folder (export bundles land here; host-bind mounted in prod).
pub fn exports_dir() -> PathBuf {
    if let Ok(v) = std::env::var("EXPORTS_DIR") {
        return PathBuf::from(v);
    }
    data_dir().join("exports")
}

/// The imports folder (user-scp'd bundles are imported from here).
pub fn imports_dir() -> PathBuf {
    if let Ok(v) = std::env::var("IMPORTS_DIR") {
        return PathBuf::from(v);
    }
    data_dir().join("imports")
}

fn data_dir() -> PathBuf {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:./data/litebin.db".into());
    crate::backup::resolve_data_dir(&url).unwrap_or_else(|| std::path::PathBuf::from("data"))
}

/// A source or target for project payloads: the orchestrator's own Docker
/// (`Local`) or a remote agent node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeRef {
    Local,
    Agent(String),
}

impl NodeRef {
    /// `"local"` for the orchestrator's own Docker, the node id otherwise.
    pub fn node_id(&self) -> &str {
        match self {
            NodeRef::Local => "local",
            NodeRef::Agent(id) => id,
        }
    }

    pub async fn transfer_out(
        &self,
        state: &AppState,
        kind: &TransferKind,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = Bytes> + Send>>> {
        use futures_util::StreamExt;
        match self {
            NodeRef::Local => {
                let projects_dir = state.docker.projects_host_dir();
                let kind = local_volume_kind(state, kind);
                let s = state.docker.transfer_export(&kind, projects_dir).await?;
                Ok(Box::pin(s.map(|chunk| chunk.unwrap_or_default())))
            }
            NodeRef::Agent(node_id) => {
                let agent = crate::nodes::client::AgentClient::resolve(state, node_id).await?;
                let s = agent.transfer_export_stream(kind).await?;
                Ok(Box::pin(s.map(|chunk| chunk.unwrap_or_default())))
            }
        }
    }

    pub async fn transfer_in(
        &self,
        state: &AppState,
        kind: &TransferKind,
        tar: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
    ) -> anyhow::Result<()> {
        match self {
            NodeRef::Local => {
                let projects_dir = state.docker.projects_host_dir();
                let kind = local_volume_kind(state, kind);
                state.docker.transfer_import(&kind, projects_dir, tar).await
            }
            NodeRef::Agent(node_id) => {
                let agent = crate::nodes::client::AgentClient::resolve(state, node_id).await?;
                agent.transfer_import(kind, tar).await.map_err(|e| anyhow::anyhow!("{e}"))
            }
        }
    }

    /// Node architecture from the `nodes` row (the heartbeat keeps the `local`
    /// row fresh); None when unreported.
    pub async fn architecture(&self, state: &AppState) -> Option<String> {
        sqlx::query_scalar("SELECT architecture FROM nodes WHERE id = ?")
            .bind(self.node_id())
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .flatten()
    }
}

/// Copy one Docker volume. The target name may differ — both the local
/// manager and the agent accept a free target name, so renames are free.
pub async fn transfer_volume(
    state: &AppState,
    src: &NodeRef,
    dst: &NodeRef,
    from_name: &str,
    to_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(%from_name, %to_name, src = src.node_id(), dst = dst.node_id(), "transferring volume");
    let stream = src.transfer_out(state, &TransferKind::Volume(from_name.to_string())).await?;
    dst.transfer_in(state, &TransferKind::Volume(to_name.to_string()), stream).await
}

/// Copy a project dir. When the id changes (duplicate/import) the tar's
/// top-level `{old_id}/` directory is re-rooted to `{new_id}/` and `.env*` is
/// optionally filtered (`.env.l8bin` snapshots are always dropped — they are
/// regenerated at start). `tmp_dir` spools the rewrite.
pub async fn transfer_project_dir(
    state: &AppState,
    src: &NodeRef,
    dst: &NodeRef,
    old_id: &str,
    new_id: &str,
    include_env: bool,
    tmp_dir: &Path,
) -> anyhow::Result<()> {
    tracing::info!(old_id, new_id, src = src.node_id(), dst = dst.node_id(), "transferring project dir");
    let raw = src.transfer_out(state, &TransferKind::ProjectDir(old_id.to_string())).await?;
    let tar: Pin<Box<dyn Stream<Item = Bytes> + Send>> = if old_id == new_id && include_env {
        raw
    } else {
        reroot::reroot(raw, old_id, new_id, include_env, tmp_dir).await?
    };
    import_project_dir(state, dst, new_id, tar, tmp_dir).await
}

/// Import a project-dir tar (top-level `{project_id}/`) into `dst`. A remote
/// node also gets a copy on the orchestrator: start and recreate of a remote
/// compose project read `projects/{id}/compose.yaml` here, not on the node.
pub async fn import_project_dir(
    state: &AppState,
    dst: &NodeRef,
    project_id: &str,
    tar: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
    tmp_dir: &Path,
) -> anyhow::Result<()> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    if dst == &NodeRef::Local {
        return dst.transfer_in(state, &TransferKind::ProjectDir(project_id.to_string()), tar).await;
    }

    // Spooled once, delivered twice.
    tokio::fs::create_dir_all(tmp_dir).await?;
    let spool = tmp_dir.join(format!("project-dir-{}.tar", uuid::Uuid::new_v4().simple()));
    let mut reader = StreamReader::new(tar.map(std::io::Result::Ok));
    let written = async {
        let mut file = tokio::fs::File::create(&spool).await?;
        tokio::io::copy(&mut reader, &mut file).await?;
        file.flush().await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = written {
        let _ = tokio::fs::remove_file(&spool).await;
        return Err(e);
    }

    let result = async {
        let file = tokio::fs::File::open(&spool).await?;
        let stream: Pin<Box<dyn Stream<Item = Bytes> + Send>> =
            Box::pin(tokio_util::io::ReaderStream::new(file).map(|chunk| chunk.unwrap_or_default()));
        dst.transfer_in(state, &TransferKind::ProjectDir(project_id.to_string()), stream).await?;
        let (spool, project_id) = (spool.clone(), project_id.to_string());
        tokio::task::spawn_blocking(move || {
            let dest = litebin_common::types::projects_dir().join(&project_id);
            keep_local_copy(&spool, &project_id, &dest)
        })
        .await??;
        anyhow::Ok(())
    }
    .await;
    let _ = tokio::fs::remove_file(&spool).await;
    result
}

/// Write a project-dir tar's top-level files into `dest_dir`. `.env*` is never
/// written and sub-directories (relative binds) are skipped: the orchestrator's
/// copy exists for `compose.yaml`, which start and recreate read from it.
fn keep_local_copy(tar_path: &Path, project_id: &str, dest_dir: &Path) -> anyhow::Result<()> {
    use std::io::Read;

    std::fs::create_dir_all(dest_dir)?;
    let mut archive = tar::Archive::new(std::fs::File::open(tar_path)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        let path_str = path.to_string_lossy();
        let normalized = path_str.strip_prefix("./").unwrap_or(&path_str);
        // Entries outside `{project_id}/` are rejected — this doubles as the path-traversal guard.
        let rest = Path::new(normalized)
            .strip_prefix(project_id)
            .map_err(|_| anyhow::anyhow!("project-dir tar entry '{normalized}' is outside '{project_id}/'"))?;
        if rest.components().count() != 1 || !entry.header().entry_type().is_file() {
            continue;
        }
        let name = rest.to_string_lossy();
        if name.starts_with(".env") {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        std::fs::write(dest_dir.join(rest), data)?;
    }
    Ok(())
}

/// Copy an uploaded (`sha256:`) image via docker save/load. Registry refs are
/// never moved — the target pulls them fresh.
pub async fn transfer_image(
    state: &AppState,
    src: &NodeRef,
    dst: &NodeRef,
    image: &str,
    project_id: &str,
) -> anyhow::Result<()> {
    tracing::info!(image, src = src.node_id(), dst = dst.node_id(), "transferring image");
    let stream = src.transfer_out(state, &TransferKind::Image(image.to_string())).await?;
    load_image_and_repoint(state, dst, image, stream, project_id).await
}

/// Load an uploaded-image tar on the target node and repoint the project's
/// image references to the reference that daemon resolves (manifest and
/// config digests differ across image stores).
pub async fn load_image_and_repoint(
    state: &AppState,
    dst: &NodeRef,
    image: &str,
    tar: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
    project_id: &str,
) -> anyhow::Result<()> {
    let effective = match dst {
        NodeRef::Local => {
            use futures_util::StreamExt;
            let tar = tar.map(Ok::<_, std::io::Error>);
            let loaded = state.docker.load_image(tar).await?;
            if state.docker.inspect_image_id(image).await.is_ok() {
                image.to_string()
            } else {
                loaded.first().cloned().ok_or_else(|| anyhow::anyhow!("image load reported no reference"))?
            }
        }
        NodeRef::Agent(node_id) => {
            use futures_util::StreamExt;
            let agent = crate::nodes::client::AgentClient::resolve(state, node_id).await?;
            let body = reqwest::Body::wrap_stream(tar.map(Ok::<_, std::io::Error>));
            agent.load_image_stream(image, body).await.map_err(|e| anyhow::anyhow!("{e}"))?.image_id
        }
    };

    if effective != image {
        tracing::info!(project = project_id, from = image, to = %effective, "repointing image ref after load");
        sqlx::query("UPDATE projects SET image = ? WHERE id = ? AND image = ?")
            .bind(&effective)
            .bind(project_id)
            .bind(image)
            .execute(&state.db)
            .await?;
        sqlx::query("UPDATE project_services SET image = ? WHERE project_id = ? AND image = ?")
            .bind(&effective)
            .bind(project_id)
            .bind(image)
            .execute(&state.db)
            .await?;
    }
    Ok(())
}

/// Relative binds (`projects/…` scoped names) must be mounted by HOST path —
/// Docker rejects them as volume names. Named volumes and absolute binds pass
/// through unchanged. Local-node transfers only; agents resolve on their side.
pub(crate) fn local_volume_kind(state: &AppState, kind: &TransferKind) -> TransferKind {
    match kind {
        TransferKind::Volume(v) if v.starts_with("projects/") => {
            TransferKind::Volume(resolve_scoped_volume(v, state.docker.projects_host_dir()))
        }
        _ => kind.clone(),
    }
}

fn resolve_scoped_volume(scoped: &str, host_projects_dir: Option<&str>) -> String {
    match (scoped.strip_prefix("projects/"), host_projects_dir) {
        (Some(rest), Some(host)) => format!("{host}/{rest}"),
        _ => scoped.to_string(),
    }
}

/// Re-scope a scoped volume/bind name from one project id to another:/// `litebin_{old}_{name}` → `litebin_{new}_{name}`, `projects/{old}/…` →
/// `projects/{new}/…`. Absolute binds and unknown shapes pass through.
pub fn rescope_volume(scoped: &str, old_id: &str, new_id: &str) -> String {
    if let Some(rest) = scoped.strip_prefix(&format!("litebin_{old_id}_")) {
        scope_volume_source(rest, new_id)
    } else if let Some(rest) = scoped.strip_prefix(&format!("projects/{old_id}/")) {
        format!("projects/{new_id}/{rest}")
    } else {
        scoped.to_string()
    }
}

/// Directory for copy-engine spool files. Prefers the orchestrator data dir
/// (resolved from DATABASE_URL); falls back to the system temp dir for
/// in-memory test databases.
pub fn spool_dir(state: &AppState) -> PathBuf {
    crate::backup::resolve_data_dir(&state.config.database_url)
        .map(|d| d.join("tmp"))
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use super::{rescope_volume, resolve_scoped_volume};

    #[test]
    fn rescopes_named_volumes_and_relative_binds() {
        assert_eq!(rescope_volume("litebin_old_pgdata", "old", "new"), "litebin_new_pgdata");
        assert_eq!(rescope_volume("projects/old/data", "old", "new"), "projects/new/data");
        // Default-name single-service volumes (scoped with the project id itself).
        assert_eq!(rescope_volume("litebin_old_old", "old", "new"), "litebin_new_old");
    }

    #[test]
    fn passes_through_absolute_binds_and_unknown_shapes() {
        assert_eq!(rescope_volume("/srv/shared", "old", "new"), "/srv/shared");
        assert_eq!(rescope_volume("some_other_volume", "old", "new"), "some_other_volume");
    }

    #[test]
    fn resolves_relative_binds_to_host_paths() {
        assert_eq!(
            resolve_scoped_volume("projects/food/data", Some("/srv/litebin/projects")),
            "/srv/litebin/projects/food/data"
        );
        assert_eq!(resolve_scoped_volume("projects/food/data", None), "projects/food/data");
        assert_eq!(resolve_scoped_volume("litebin_food_pgdata", Some("/srv/litebin/projects")), "litebin_food_pgdata");
    }

    #[test]
    fn local_copy_keeps_top_level_files_only() {
        use std::path::Path;

        use super::keep_local_copy;

        fn write_tar(path: &Path, entries: &[(&str, &[u8])]) {
            let mut builder = tar::Builder::new(std::fs::File::create(path).unwrap());
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, *data).unwrap();
            }
            builder.finish().unwrap();
        }

        let tmp = std::env::temp_dir().join(format!("l8b-local-copy-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let dest = tmp.join("out");
        let tar = tmp.join("dir.tar");
        write_tar(
            &tar,
            &[
                ("app/compose.yaml", b"services: {}\n"),
                ("app/.env", b"SECRET=1\n"),
                ("app/.env.production", b"X=1\n"),
                ("app/README.md", b"readme"),
                ("app/data/blob.bin", b"bind data"),
            ],
        );

        keep_local_copy(&tar, "app", &dest).unwrap();

        assert_eq!(std::fs::read_to_string(dest.join("compose.yaml")).unwrap(), "services: {}\n");
        assert!(dest.join("README.md").exists());
        // No secrets and no relative-bind data on the orchestrator's copy.
        assert!(!dest.join(".env").exists());
        assert!(!dest.join(".env.production").exists());
        assert!(!dest.join("data").exists());

        // An entry outside the project dir is rejected.
        let stray = tmp.join("stray.tar");
        write_tar(&stray, &[("other/secret", b"x")]);
        assert!(keep_local_copy(&stray, "app", &dest).is_err());

        std::fs::remove_dir_all(&tmp).ok();
    }
}
