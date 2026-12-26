mod cache;
mod images;
#[cfg(test)]
mod tests;

pub use cache::{backup_cache_usage, clean_backup_caches, remove_project_image_cache};
pub use images::validate_image_refs;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{CreateContainerOptions, LogsOptions, RemoveContainerOptions, StartContainerOptions};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::DockerManager;
use cache::RUSTIC_CACHE_DIR;

const BACKUP_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const INIT_TIMEOUT: Duration = Duration::from_secs(120);
const HELPER_PREFIX: &str = "l8b-rustic-";
const COPY_HELPER_PREFIX: &str = "l8b-backup-copy-";
const BUSYBOX_IMAGE: &str = "busybox:1.36";
const STAGE_BUFFER_MIN: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RusticBackupSpec {
    pub project_id: String,
    pub named_volumes: Vec<String>,
    pub repository: String,
    pub password: String,
    pub tags: Vec<String>,
    pub initialize_repo: bool,
    /// Include top-level project `.env*` files (`.env.l8bin` is always excluded).
    pub include_env: bool,
}

#[derive(Debug, Clone)]
pub struct RusticBackupResult {
    pub snapshot_id: String,
    pub data_added_packed: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RusticBackupImagesSpec {
    pub parent_snapshot_id: String,
    pub project_id: String,
    pub image_refs: Vec<String>,
    pub repository: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema, PartialEq, Eq)]
pub struct RusticCapturedImage {
    pub image_ref: String,
    pub manifest_digest: String,
    pub layers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RusticImagesBackupResult {
    pub images_snapshot_id: String,
    pub captured_images: Vec<RusticCapturedImage>,
    pub captured_new: usize,
    pub cached_reused: usize,
}

#[derive(Debug, Clone)]
pub struct ExportStage {
    pub name: String,
    pub host_dir: String,
    pub container_dir: PathBuf,
}

/// Remove local backup stage dirs left by a killed process.
pub fn cleanup_stale_backup_stages() {
    let dir = crate::types::projects_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".l8b-backup-stage-")
            && !name.starts_with(".l8b-backup-images-")
            && !name.starts_with(".l8b-export-")
            && !name.starts_with(".l8b-import-")
            && !name.starts_with(".l8b-staging-")
            && !name.starts_with(".l8b-restore-old-")
            && !name.starts_with(".l8b-restore-config-")
        {
            continue;
        }
        let path = entry.path();
        let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => tracing::info!(stage = %path.display(), "removed stale backup stage"),
            Err(error) => {
                tracing::warn!(stage = %path.display(), error = %error, "failed to remove stale backup stage")
            }
        }
    }
}

impl DockerManager {
    /// Image that carries the rustic binary (the running platform container).
    pub async fn backup_helper_image(&self) -> anyhow::Result<String> {
        if let Ok(value) = std::env::var("LITEBIN_BACKUP_HELPER_IMAGE")
            && !value.trim().is_empty()
        {
            return Ok(value.trim().to_string());
        }
        let hostname = std::env::var("HOSTNAME").unwrap_or_default();
        if !hostname.is_empty()
            && let Ok(info) = self.docker.inspect_container(&hostname, None).await
            && let Some(image) = info.config.and_then(|config| config.image)
            && !image.is_empty()
        {
            return Ok(image);
        }
        anyhow::bail!("could not determine backup helper image; set LITEBIN_BACKUP_HELPER_IMAGE")
    }

    /// Initialize a rustic repository; an already-initialized repository is a no-op.
    pub async fn rustic_init_repository(&self, repository: &str, password: &str) -> anyhow::Result<()> {
        let script = self.rustic_script(repository, password);
        let (exit_code, output) = self
            .run_rustic_container(vec!["init".to_string()], Vec::new(), script, INIT_TIMEOUT, "rustic init")
            .await?;
        if exit_code == 0 || output.to_lowercase().contains("already exists") {
            return Ok(());
        }
        anyhow::bail!("rustic init failed (exit {exit_code}): {}", output.trim())
    }

    /// Stop briefly, copy project files and named volumes into an export stage.
    pub async fn stage_project_for_export(
        &self,
        project_id: &str,
        named_volumes: &[String],
        include_env: bool,
    ) -> anyhow::Result<ExportStage> {
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let project_host_dir = format!("{host_projects_root}/{project_id}/");
        if !crate::types::projects_dir().join(project_id).is_dir() {
            anyhow::bail!("project directory not found: {project_id}");
        }
        let volume_specs = stage_volume_specs(named_volumes);
        let source_binds = source_binds(&project_host_dir, &volume_specs);
        let preflight = self
            .run_busybox(
                source_binds.clone(),
                "du -sk /source | cut -f1; df -Pk /source/project | tail -1 | awk '{print $4}'",
                "export preflight",
            )
            .await?;
        if preflight.0 != 0 {
            anyhow::bail!("export stage preflight failed (exit {}): {}", preflight.0, preflight.1.trim());
        }
        let mut lines = preflight.1.lines().map(str::trim).filter(|line| !line.is_empty());
        let data_kb: u64 = lines.next().and_then(|value| value.parse().ok()).unwrap_or(0);
        let free_kb: u64 = lines.next().and_then(|value| value.parse().ok()).unwrap_or(0);
        let data_bytes = data_kb.saturating_mul(1024);
        let free_bytes = free_kb.saturating_mul(1024);
        let buffer = (data_bytes / 10).max(STAGE_BUFFER_MIN);
        let required = data_bytes.saturating_add(buffer);
        if data_bytes == 0 || free_bytes < required {
            anyhow::bail!(
                "insufficient export stage space: need {} ({} data + {} buffer), free {}",
                human_bytes(required),
                human_bytes(data_bytes),
                human_bytes(buffer),
                human_bytes(free_bytes)
            );
        }

        let stage_name = format!(".l8b-export-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>());
        let stage_host_dir = format!("{host_projects_root}/{stage_name}");
        let mut running: Vec<String> = Vec::new();
        let workload_ids = self.list_project_workload_containers(project_id).await?;
        for id in &workload_ids {
            let is_running = self
                .docker
                .inspect_container(id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.running)
                .unwrap_or(false);
            if is_running {
                if let Err(error) = self.stop_container(id).await {
                    for stopped_id in &running {
                        let _ = self.docker.start_container(stopped_id, None::<StartContainerOptions>).await;
                    }
                    return Err(anyhow::anyhow!("stopping project container failed: {error}"));
                }
                running.push(id.clone());
            }
        }

        let mut copy_binds = source_binds;
        copy_binds.push(format!("{stage_host_dir}:/stage:rw"));
        let include_env_flag = if include_env { "1" } else { "0" };
        let copy_script = format!(
            "set -eu\n             mkdir -p /stage/project /stage/volumes\n             cp -a /source/project/. /stage/project/\n             if [ -d /source/volumes ]; then for v in /source/volumes/*; do [ -e \"$v\" ] || continue; n=${{v##*/}}; mkdir -p \"/stage/volumes/$n\"; cp -a \"$v/.\" \"/stage/volumes/$n/\"; done; fi\n             rm -f /stage/project/.env.l8bin\n             if [ \"{include_env_flag}\" = 0 ]; then for f in /stage/project/.env*; do [ -e \"$f\" ] || continue; rm -rf \"$f\"; done; fi\n"
        );
        let copy_result = self.run_busybox(copy_binds, &copy_script, "export stage copy").await;
        for id in &running {
            if let Err(error) = self.docker.start_container(id, None::<StartContainerOptions>).await {
                tracing::warn!(container_id = %id, error = %error, "failed to restart project container after export stage copy");
            }
        }
        match copy_result {
            Ok((0, _)) => {
                let container_dir = crate::types::projects_dir().join(&stage_name);
                Ok(ExportStage { name: stage_name, host_dir: stage_host_dir, container_dir })
            }
            Ok((code, output)) => {
                let _ = self.cleanup_export_stage(&stage_name).await;
                Err(anyhow::anyhow!("export stage copy failed (exit {code}): {}", output.trim()))
            }
            Err(error) => {
                let _ = self.cleanup_export_stage(&stage_name).await;
                Err(error)
            }
        }
    }

    /// Remove an export stage directory and its contents.
    pub async fn cleanup_export_stage(&self, stage_name: &str) -> anyhow::Result<()> {
        if !stage_name.starts_with(".l8b-export-") || stage_name.contains('/') || stage_name.contains("..") {
            anyhow::bail!("invalid export stage name");
        }
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let cleanup_binds = vec![format!("{host_projects_root}:/host-projects:rw")];
        let cleanup = format!("rm -rf \"/host-projects/{stage_name}\"");
        let (code, output) = self.run_busybox(cleanup_binds, &cleanup, "export stage cleanup").await?;
        if code != 0 {
            anyhow::bail!("export stage cleanup failed (exit {code}): {}", output.trim());
        }
        Ok(())
    }

    /// Frozen local stage: preflight disk, stop briefly, copy project + volumes,
    /// restart, then run rustic against the stage while the project runs.
    pub async fn rustic_backup_project(&self, spec: &RusticBackupSpec) -> anyhow::Result<RusticBackupResult> {
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let project_host_dir = format!("{host_projects_root}/{}/", spec.project_id);
        if !crate::types::projects_dir().join(&spec.project_id).is_dir() {
            anyhow::bail!("project directory not found: {}", spec.project_id);
        }
        let volume_specs = stage_volume_specs(&spec.named_volumes);
        let source_binds = source_binds(&project_host_dir, &volume_specs);

        // Preflight free space before stopping anything: stage size == data + buffer.
        let preflight = self
            .run_busybox(
                source_binds.clone(),
                "du -sk /source | cut -f1; df -Pk /source/project | tail -1 | awk '{print $4}'",
                "backup preflight",
            )
            .await?;
        if preflight.0 != 0 {
            anyhow::bail!("backup stage preflight failed (exit {}): {}", preflight.0, preflight.1.trim());
        }
        let mut lines = preflight.1.lines().map(str::trim).filter(|l| !l.is_empty());
        let data_kb: u64 = lines.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let free_kb: u64 = lines.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let data_bytes = data_kb.saturating_mul(1024);
        let free_bytes = free_kb.saturating_mul(1024);
        let buffer = (data_bytes / 10).max(STAGE_BUFFER_MIN);
        let required = data_bytes.saturating_add(buffer);
        if data_bytes == 0 || free_bytes < required {
            anyhow::bail!(
                "insufficient local stage space: need {} ({} data + {} buffer), free {}",
                human_bytes(required),
                human_bytes(data_bytes),
                human_bytes(buffer),
                human_bytes(free_bytes)
            );
        }

        if spec.initialize_repo {
            self.rustic_init_repository(&spec.repository, &spec.password).await?;
        }

        let stage_name = format!(".l8b-backup-stage-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>());
        let stage_host_dir = format!("{host_projects_root}/{stage_name}");
        let mut running: Vec<String> = Vec::new();
        let workload_ids = self.list_project_workload_containers(&spec.project_id).await?;
        for id in &workload_ids {
            let is_running = self
                .docker
                .inspect_container(id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.running)
                .unwrap_or(false);
            if is_running {
                if let Err(error) = self.stop_container(id).await {
                    for stopped_id in &running {
                        let _ = self.docker.start_container(stopped_id, None::<StartContainerOptions>).await;
                    }
                    return Err(anyhow::anyhow!("stopping project container failed: {error}"));
                }
                running.push(id.clone());
            }
        }

        let mut copy_binds = source_binds;
        copy_binds.push(format!("{stage_host_dir}:/stage:rw"));
        let include_env_flag = if spec.include_env { "1" } else { "0" };
        let copy_script = format!(
            "set -eu\n             mkdir -p /stage/project /stage/volumes\n             cp -a /source/project/. /stage/project/\n             if [ -d /source/volumes ]; then for v in /source/volumes/*; do [ -e \"$v\" ] || continue; n=${{v##*/}}; mkdir -p \"/stage/volumes/$n\"; cp -a \"$v/.\" \"/stage/volumes/$n/\"; done; fi\n             rm -f /stage/project/.env.l8bin\n             if [ \"{include_env_flag}\" = 0 ]; then for f in /stage/project/.env*; do [ -e \"$f\" ] || continue; rm -rf \"$f\"; done; fi\n"
        );
        let copy_result = self.run_busybox(copy_binds, &copy_script, "backup stage copy").await;

        for id in &running {
            if let Err(error) = self.docker.start_container(id, None::<StartContainerOptions>).await {
                tracing::warn!(container_id = %id, error = %error, "failed to restart project container after stage copy");
            }
        }

        let result = match copy_result {
            Ok((0, _)) => self.run_rustic_backup_helper(spec, Some(&stage_host_dir)).await,
            Ok((code, output)) => {
                Err(anyhow::anyhow!("local backup stage copy failed (exit {code}): {}", output.trim()))
            }
            Err(error) => Err(error),
        };
        let cleanup_binds = vec![format!("{host_projects_root}:/host-projects:rw")];
        let cleanup = format!("rm -rf \"/host-projects/{stage_name}\"");
        match self.run_busybox(cleanup_binds, &cleanup, "backup stage cleanup").await {
            Ok((0, _)) => {}
            Ok((code, output)) => {
                tracing::warn!(stage = %stage_name, code, error = %output.trim(), "backup stage cleanup failed");
            }
            Err(error) => {
                tracing::warn!(stage = %stage_name, error = %error, "backup stage cleanup failed");
            }
        }
        result
    }

    pub(super) fn rustic_script(&self, repository: &str, password: &str) -> Vec<String> {
        let cache_dir = if self.projects_host_dir().is_some() { "/rustic-cache" } else { "/tmp/rustic-cache" };
        vec![
            format!("RUSTIC_REPOSITORY={repository}"),
            format!("RUSTIC_PASSWORD={password}"),
            "HOME=/tmp".to_string(),
            format!("RUSTIC_CACHE_DIR={cache_dir}"),
            "RUSTIC_LOG_LEVEL=error".to_string(),
        ]
    }

    async fn run_rustic_backup_helper(
        &self,
        spec: &RusticBackupSpec,
        stage_host_dir: Option<&str>,
    ) -> anyhow::Result<RusticBackupResult> {
        let binds = match stage_host_dir {
            Some(stage) => vec![format!("{stage}:/sources:ro")],
            None => {
                let mut binds = Vec::new();
                for (index, volume) in stage_volume_specs(&spec.named_volumes) {
                    binds.push(format!("{volume}:/sources/volumes/v{index}:ro"));
                }
                binds
            }
        };
        let mut args = vec![
            "backup".to_string(),
            "/sources".to_string(),
            "--json".to_string(),
            "--host".to_string(),
            "litebin".to_string(),
            "--ignore-inode".to_string(),
        ];
        for tag in &spec.tags {
            args.push("--tag".to_string());
            args.push(tag.clone());
        }
        // Runtime `.env.l8bin` is generated at start and never backed up.
        args.push("--glob".to_string());
        args.push("!**/project/.env.l8bin".to_string());
        if !spec.include_env {
            args.push("--glob".to_string());
            args.push("!**/project/.env*".to_string());
        }
        let script = self.rustic_script(&spec.repository, &spec.password);
        let (exit_code, output) =
            self.run_rustic_container(args, binds, script, BACKUP_TIMEOUT, "rustic backup").await?;
        if exit_code != 0 {
            anyhow::bail!("rustic backup failed (exit {exit_code}): {}", output.trim());
        }
        parse_rustic_json(&output)
    }

    pub(super) async fn run_busybox(
        &self,
        binds: Vec<String>,
        script: &str,
        label: &str,
    ) -> anyhow::Result<(i64, String)> {
        self.pull_image_with_opts(BUSYBOX_IMAGE, false).await?;
        let helper_name = format!("{COPY_HELPER_PREFIX}{:x}", rand::random::<u64>());
        let body = ContainerCreateBody {
            image: Some(BUSYBOX_IMAGE.to_string()),
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            cmd: Some(vec![script.to_string()]),
            labels: Some(HashMap::from([("litebin.backup".to_string(), "copy".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(binds),
                network_mode: Some("none".to_string()),
                cap_drop: Some(vec!["ALL".to_string()]),
                // Read rootless project files; preserve/clean staged ownership.
                cap_add: Some(vec![
                    "DAC_OVERRIDE".to_string(),
                    "DAC_READ_SEARCH".to_string(),
                    "CHOWN".to_string(),
                    "FOWNER".to_string(),
                ]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(512 * 1024 * 1024),
                nano_cpus: Some(1_000_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions { name: Some(helper_name.clone()), platform: String::new() }),
                body,
            )
            .await?;
        let helper_id = created.id;
        let outcome = async {
            self.docker.start_container(&helper_id, None::<StartContainerOptions>).await?;
            let deadline = tokio::time::Instant::now() + BACKUP_TIMEOUT;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("{label} timed out");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                let info = self.docker.inspect_container(&helper_id, None).await?;
                let running = info.state.as_ref().and_then(|state| state.running).unwrap_or(false);
                if !running {
                    break;
                }
            }
            let exit_code = self
                .docker
                .inspect_container(&helper_id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.exit_code)
                .unwrap_or(-1);
            let output = self.helper_logs(&helper_id).await;
            Ok::<(i64, String), anyhow::Error>((exit_code, output))
        }
        .await;
        let _ = self
            .docker
            .remove_container(&helper_id, Some(RemoveContainerOptions { force: true, v: false, link: false }))
            .await;
        outcome
    }

    pub(super) async fn run_rustic_container(
        &self,
        args: Vec<String>,
        mut binds: Vec<String>,
        env: Vec<String>,
        timeout: Duration,
        label: &str,
    ) -> anyhow::Result<(i64, String)> {
        let image = self.backup_helper_image().await?;
        if let Some(host_projects_dir) = self.projects_host_dir() {
            let cache_path = crate::types::projects_dir().join(RUSTIC_CACHE_DIR);
            if let Err(error) = tokio::fs::create_dir_all(&cache_path).await {
                tracing::warn!(cache = %cache_path.display(), error = %error, "failed to create persistent rustic cache dir");
            } else {
                let host_root = host_projects_dir.trim_end_matches('/');
                binds.push(format!("{host_root}/{RUSTIC_CACHE_DIR}:/rustic-cache:rw"));
            }
        }
        let helper_name = format!("{HELPER_PREFIX}{:x}", rand::random::<u64>());
        let network_mode = std::env::var("LITEBIN_BACKUP_HELPER_NETWORK").ok().filter(|value| !value.trim().is_empty());
        let body = ContainerCreateBody {
            image: Some(image),
            entrypoint: Some(vec!["/usr/local/bin/rustic".to_string()]),
            cmd: Some(args),
            env: Some(env),
            labels: Some(HashMap::from([("litebin.backup".to_string(), "rustic".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(binds),
                network_mode,
                cap_drop: Some(vec!["ALL".to_string()]),
                // Stage keeps original ownership/modes on read-only mounts.
                cap_add: Some(vec!["DAC_READ_SEARCH".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(512 * 1024 * 1024),
                nano_cpus: Some(1_000_000_000),
                tmpfs: Some(HashMap::from([("/tmp".to_string(), "rw,noexec,nosuid,size=128m".to_string())])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions { name: Some(helper_name.clone()), platform: String::new() }),
                body,
            )
            .await?;
        let helper_id = created.id;
        let outcome = async {
            self.docker.start_container(&helper_id, None::<StartContainerOptions>).await?;
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("{label} timed out");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                let info = self.docker.inspect_container(&helper_id, None).await?;
                let running = info.state.as_ref().and_then(|state| state.running).unwrap_or(false);
                if !running {
                    break;
                }
            }
            let exit_code = self
                .docker
                .inspect_container(&helper_id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.exit_code)
                .unwrap_or(-1);
            let output = self.helper_logs(&helper_id).await;
            Ok::<(i64, String), anyhow::Error>((exit_code, output))
        }
        .await;

        let _ = self
            .docker
            .remove_container(&helper_id, Some(RemoveContainerOptions { force: true, v: false, link: false }))
            .await;
        outcome
    }

    async fn helper_logs(&self, helper_id: &str) -> String {
        let options = LogsOptions {
            stdout: true,
            stderr: true,
            tail: "all".to_string(),
            timestamps: false,
            ..Default::default()
        };
        let mut stream = self.docker.logs(helper_id, Some(options));
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            if let Ok(log) = item {
                out.push_str(&String::from_utf8_lossy(&log.into_bytes()));
            }
        }
        out
    }
}

fn stage_volume_specs(named_volumes: &[String]) -> Vec<(usize, String)> {
    named_volumes
        .iter()
        .enumerate()
        .filter(|(_, volume)| !volume.is_empty() && !volume.starts_with('/') && !volume.starts_with("projects/"))
        .map(|(index, volume)| (index, volume.clone()))
        .collect()
}

fn source_binds(project_host_dir: &str, volumes: &[(usize, String)]) -> Vec<String> {
    let mut binds = vec![format!("{project_host_dir}:/source/project:ro")];
    for (index, volume) in volumes {
        binds.push(format!("{volume}:/source/volumes/v{index}:ro"));
    }
    binds
}

pub(super) fn human_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    for unit in units {
        if value < 1024.0 || unit == "TiB" {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{bytes} B")
}

pub(super) fn parse_rustic_json(output: &str) -> anyhow::Result<RusticBackupResult> {
    let start = output.find('{').ok_or_else(|| anyhow::anyhow!("rustic produced no JSON output"))?;
    let end = output.rfind('}').ok_or_else(|| anyhow::anyhow!("rustic produced incomplete JSON output"))?;
    let value: Value = serde_json::from_str(&output[start..=end])
        .map_err(|error| anyhow::anyhow!("invalid rustic JSON output: {error}"))?;
    let snapshot_id = value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| value.get("snapshot").and_then(|s| s.get("id")).and_then(Value::as_str))
        .ok_or_else(|| anyhow::anyhow!("rustic JSON missing snapshot id"))?
        .to_string();
    let data_added_packed = value
        .get("snapshot")
        .and_then(|s| s.get("data_added_packed"))
        .or_else(|| value.get("data_added_packed"))
        .and_then(Value::as_u64);
    Ok(RusticBackupResult { snapshot_id, data_added_packed })
}
