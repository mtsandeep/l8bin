use std::collections::HashMap;

use bollard::auth::DockerCredentials;
use bollard::models::{
    ContainerSummaryStateEnum, EndpointSettings, NetworkConnectRequest, NetworkCreateRequest, NetworkDisconnectRequest,
};
use bollard::query_parameters::{
    CreateImageOptions, ImportImageOptions, ListContainersOptions, ListImagesOptions, PruneImagesOptions,
    RemoveContainerOptions, RemoveImageOptions, RemoveVolumeOptions, StatsOptions, TagImageOptionsBuilder,
};
use futures_util::StreamExt;

use crate::sync;
use crate::types::{VolumeKind, classify_volume, project_network_name};

use super::{ContainerStats, CpuSample, DiskUsage, DockerErrorKind, DockerManager};

/// Networks the agent/orchestrator should join for app proxying.
/// Excludes the shared default network and private Docker observation networks.
/// Callback receiving Docker's native pull output lines.
pub type ProgressCallback = Box<dyn Fn(&str) + Send + Sync>;

/// Docker Engine API pulls ALL tags when no tag is specified — default to :latest.
fn default_tag(image: &str) -> String {
    if image.contains(':') && !image.starts_with("sha256:") { image.to_string() } else { format!("{image}:latest") }
}

/// Below the default of 0, so the LiteBin network stays the gateway.
const PROJECT_NETWORK_GW_PRIORITY: i64 = -1;

/// Split `repo[:tag]` into (repo, tag); bare refs default to `latest`.
/// A colon whose right side contains `/` is a registry host port, not a tag.
pub(crate) fn split_repo_tag(image_ref: &str) -> (&str, &str) {
    match image_ref.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo, tag),
        _ => (image_ref, "latest"),
    }
}

pub(crate) fn is_app_project_network(name: &str) -> bool {
    name.starts_with("litebin-") && name != crate::types::DEFAULT_DOCKER_NETWORK && !name.ends_with("-docker-observe")
}

/// Resolve a LiteBin-scoped relative bind (`projects/...`) to the on-disk path.
/// Uses `/app/projects` when mounted (agent), otherwise cwd-relative `projects/`.
pub(crate) fn relative_bind_host_path(scoped_name: &str) -> std::path::PathBuf {
    if let Some(rest) = scoped_name.strip_prefix("projects/") {
        crate::types::projects_dir().join(rest)
    } else {
        std::path::PathBuf::from(scoped_name)
    }
}

impl DockerManager {
    pub async fn ensure_network(&self) -> anyhow::Result<()> {
        let networks = self.docker.list_networks(None).await?;
        let exists = networks.iter().any(|n| n.name.as_deref().map(|name| name == self.network).unwrap_or(false));

        if !exists {
            self.docker
                .create_network(NetworkCreateRequest {
                    name: self.network.clone(),
                    driver: Some("bridge".to_string()),
                    ..Default::default()
                })
                .await?;
            tracing::info!(network = %self.network, "created docker network");
        }

        Ok(())
    }

    /// Connect a container (e.g. the orchestrator) to all existing per-project networks.
    /// This ensures the orchestrator can proxy to multi-service containers after a restart.
    /// Does not join `*-docker-observe` networks (those stay private to observation workloads).
    pub async fn connect_to_project_networks(&self, container_name: &str) {
        self.leave_gateway_networks(container_name).await;
        match self.docker.list_networks(None).await {
            Ok(networks) => {
                for net in networks {
                    if let Some(name) = net.name.as_deref()
                        && is_app_project_network(name)
                        && let Err(e) = self.connect_container_to_network(container_name, name).await
                    {
                        tracing::warn!(network = name, error = %e, "failed to connect to project network");
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "failed to list networks"),
        }
    }

    /// Leave the project networks that could be this container's gateway, joined by an older
    /// version, so that they are joined again with the right priority.
    async fn leave_gateway_networks(&self, container_name: &str) {
        let Ok(info) = self.docker.inspect_container(container_name, None).await else { return };
        let joined = info.network_settings.and_then(|settings| settings.networks).unwrap_or_default();
        for (name, endpoint) in joined {
            // Docker older than 28 reports no priority and can't use one.
            if is_app_project_network(&name)
                && name != self.network
                && endpoint.gw_priority.is_some_and(|priority| priority > PROJECT_NETWORK_GW_PRIORITY)
                && let Err(e) = self.disconnect_container_from_network(container_name, &name).await
            {
                tracing::warn!(network = %name, error = %e, "failed to rejoin project network");
            }
        }
    }

    /// Replace the registry pull state (orchestrator side).
    pub fn set_registry_state(&self, wire: &crate::registry::RegistryWireConfig) {
        let state = crate::registry::registry_state(wire);
        *sync::write(&self.registry_state) = state;
    }

    /// Merge pull state carried in a deploy request (agent side).
    pub fn merge_registry_state(&self, wire: &crate::registry::RegistryWireConfig) {
        let mut guard = sync::write(&self.registry_state);
        let mut state = std::mem::take(&mut *guard);
        for config in &wire.registries {
            if let Some(host) = crate::registry::host_from_url(&config.serveraddress) {
                state.registries.insert(crate::registry::canonical_host(&host).to_string(), config.clone());
            }
        }
        if let Some(default) = wire.default.as_deref().and_then(crate::registry::host_from_url) {
            let host = crate::registry::canonical_host(&default).to_string();
            if state.registries.contains_key(&host) {
                state.default_host = Some(host);
            }
        }
        *guard = state;
    }

    /// The local reference an original image name resolved to (a mirror may
    /// rewrite the name). Container creation uses this so the container refers
    /// to the reference the image actually exists under.
    pub fn resolved_image_ref(&self, image_ref: &str) -> String {
        sync::read(&self.resolved_refs).get(image_ref).cloned().unwrap_or_else(|| image_ref.to_string())
    }

    fn remember_resolved(&self, original: &str, resolved: &str) {
        sync::write(&self.resolved_refs).insert(original.to_string(), resolved.to_string());
    }

    fn pull_candidates(&self, image: &str) -> Vec<crate::registry::PullCandidate> {
        let tagged = default_tag(image);
        let state = sync::read(&self.registry_state);
        crate::registry::pull_candidates(&tagged, &state)
    }

    fn format_bytes(bytes: i64) -> String {
        if bytes < 0 {
            return "0B".to_string();
        }
        let b = bytes as u64;
        if b >= 1024 * 1024 * 1024 {
            format!("{:.1}GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
        } else if b >= 1024 * 1024 {
            format!("{:.1}MB", b as f64 / (1024.0 * 1024.0))
        } else if b >= 1024 {
            format!("{:.1}KB", b as f64 / 1024.0)
        } else {
            format!("{}B", b as f64 / 1024.0)
        }
    }

    /// Pull a Docker image with an optional progress callback that receives Docker's
    /// native pull output (status messages, layer progress, etc.).
    ///
    /// Tries the registry's mirrors in order before the registry itself and
    /// returns the reference the image now exists under locally (mirrors
    /// rewrite the name).
    pub async fn pull_image_with_progress(
        &self,
        image: &str,
        force: bool,
        on_progress: Option<ProgressCallback>,
    ) -> anyhow::Result<String> {
        let candidates = self.pull_candidates(image);

        // Local fast path: any candidate already present wins, in mirror order.
        if !force {
            for candidate in &candidates {
                match self.docker.inspect_image(&candidate.image_ref).await {
                    Ok(_) => {
                        tracing::info!(image = %candidate.image_ref, "image exists locally, skipping pull");
                        if let Some(ref cb) = on_progress {
                            cb(&format!("Image {} exists locally, skipping pull", candidate.image_ref));
                        }
                        self.remember_resolved(image, &candidate.image_ref);
                        return Ok(candidate.image_ref.clone());
                    }
                    Err(_) => tracing::debug!(image = %candidate.image_ref, "image not found locally"),
                }
            }
        }

        let mut failures: Vec<String> = Vec::new();
        for candidate in &candidates {
            tracing::info!(image = %candidate.image_ref, mirror = candidate.is_mirror, "pulling image");
            if let Some(ref cb) = on_progress {
                cb(&format!("Pulling {}…", candidate.image_ref));
            }
            match self.pull_single(candidate, on_progress.as_ref()).await {
                Ok(()) => {
                    self.remember_resolved(image, &candidate.image_ref);
                    return Ok(candidate.image_ref.clone());
                }
                Err(e) => {
                    tracing::warn!(image = %candidate.image_ref, error = %e, "pull failed, trying next source");
                    failures.push(format!("{}: {e}", candidate.image_ref));
                }
            }
        }

        anyhow::bail!("pull failed for {image} (tried {})", failures.join("; "))
    }

    /// Stream a single pull attempt. The daemon's token-auth exchange needs
    /// decoded username/password — the raw base64 `auth` field alone is
    /// ignored (401 on ghcr & co).
    async fn pull_single(
        &self,
        candidate: &crate::registry::PullCandidate,
        on_progress: Option<&ProgressCallback>,
    ) -> anyhow::Result<()> {
        let image_ref = candidate.image_ref.clone();
        let options = CreateImageOptions { from_image: Some(image_ref.clone()), ..Default::default() };
        let credentials =
            candidate.auth.as_deref().and_then(crate::registry::decode_auth).map(|(username, password)| {
                DockerCredentials { username: Some(username), password: Some(password), ..Default::default() }
            });
        let mut stream = self.docker.create_image(Some(options), None, credentials);

        let mut last_pct: std::collections::HashMap<String, i64> = std::collections::HashMap::new();

        while let Some(result) = stream.next().await {
            match result {
                Ok(info) => {
                    if let Some(status) = &info.status {
                        // Format message like Docker CLI
                        let msg = if let Some(id) = &info.id {
                            if let Some(pd) = &info.progress_detail {
                                let current = pd.current.unwrap_or(0);
                                let total = pd.total.unwrap_or(0);
                                if total > 0 {
                                    let pct = current.saturating_mul(100) / total;
                                    // Only emit progress lines at every 10% boundary to avoid flooding
                                    let prev = last_pct.get(id).copied().unwrap_or(0);
                                    let should_emit = pct / 10 > prev / 10;
                                    last_pct.insert(id.clone(), pct);
                                    if should_emit {
                                        Some(format!(
                                            "{}: {} {}/{}",
                                            id,
                                            status,
                                            Self::format_bytes(current),
                                            Self::format_bytes(total)
                                        ))
                                    } else {
                                        None
                                    }
                                } else {
                                    last_pct.remove(id);
                                    Some(format!("{}: {}", id, status))
                                }
                            } else {
                                last_pct.remove(id);
                                Some(format!("{}: {}", id, status))
                            }
                        } else {
                            Some(status.clone())
                        };

                        if let Some(m) = msg {
                            tracing::debug!(image = %image_ref, "pull: {}", m);
                            if let Some(cb) = on_progress {
                                cb(&m);
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(image = %image_ref, error = %e, "pull failed");
                    return Err(e.into());
                }
            }
        }

        tracing::info!(image = %image_ref, "image pulled successfully");
        Ok(())
    }

    /// Pull a Docker image, optionally skipping if it exists locally.
    /// Returns the local reference the image now exists under.
    pub async fn pull_image_with_opts(&self, image: &str, force: bool) -> anyhow::Result<String> {
        self.pull_image_with_progress(image, force, None).await
    }

    /// Make `image` available before a running container is replaced with it. When
    /// a forced refresh fails, a copy already on this node is good enough: locally
    /// built images have no registry to refresh from.
    pub async fn ensure_image(&self, image: &str, force: bool) -> anyhow::Result<()> {
        // Uploaded images are loaded onto the node ahead of time.
        if image.starts_with("sha256:") {
            return Ok(());
        }
        let Err(error) = self.pull_image_with_opts(image, force).await else { return Ok(()) };
        if self.inspect_image_id(&self.resolved_image_ref(image)).await.is_ok() {
            tracing::warn!(image = %image, error = %error, "pull failed, using the copy on this node");
            return Ok(());
        }
        Err(error)
    }

    /// Pull a Docker image (always contacts the registry).
    pub async fn pull_image(&self, image: &str) -> anyhow::Result<String> {
        self.pull_image_with_opts(image, true).await
    }

    /// Ensure a per-project Docker bridge network exists (idempotent).
    /// Uses the centralized naming convention from `project_network_name()`.
    pub async fn ensure_project_network(&self, project_id: &str, instance_id: Option<&str>) -> anyhow::Result<()> {
        let network_name = project_network_name(project_id, instance_id);
        self.ensure_named_network(&network_name).await
    }

    pub async fn ensure_named_network(&self, network_name: &str) -> anyhow::Result<()> {
        let networks = self.docker.list_networks(None).await?;
        let exists = networks.iter().any(|n| n.name.as_deref().map(|name| name == network_name).unwrap_or(false));

        if !exists {
            self.docker
                .create_network(NetworkCreateRequest {
                    name: network_name.to_string(),
                    driver: Some("bridge".to_string()),
                    ..Default::default()
                })
                .await?;
            tracing::info!(network = %network_name, "created per-project docker network");
        }

        Ok(())
    }

    /// Remove a per-project Docker network (idempotent).
    pub async fn remove_project_network(&self, project_id: &str, instance_id: Option<&str>) -> anyhow::Result<()> {
        let network_name = project_network_name(project_id, instance_id);
        self.remove_named_network(&network_name).await
    }

    /// Disconnect a container from a network (idempotent).
    pub async fn disconnect_container_from_network(
        &self,
        container_name: &str,
        network_name: &str,
    ) -> anyhow::Result<()> {
        let config = NetworkDisconnectRequest { container: container_name.to_string(), force: Some(true) };
        match self.docker.disconnect_network(network_name, config).await {
            Ok(_) => {
                tracing::info!(
                    container = %container_name,
                    network = %network_name,
                    "disconnected container from network"
                );
                Ok(())
            }
            Err(e) => match DockerErrorKind::from_bollard_error(&e) {
                DockerErrorKind::NotFound | DockerErrorKind::Forbidden => {
                    tracing::debug!(
                        container = %container_name,
                        network = %network_name,
                        "container already off network"
                    );
                    Ok(())
                }
                _ => Err(e.into()),
            },
        }
    }

    /// Disconnect every remaining endpoint, then remove the network (idempotent).
    /// Needed because agent/orchestrator/caddy stay attached for proxying.
    pub async fn remove_named_network(&self, network_name: &str) -> anyhow::Result<()> {
        if let Ok(inspect) = self.docker.inspect_network(network_name, None).await
            && let Some(containers) = inspect.containers
        {
            for container_id in containers.keys() {
                let _ = self.disconnect_container_from_network(container_id, network_name).await;
            }
        }

        match self.docker.remove_network(network_name).await {
            Ok(_) => {
                tracing::info!(network = %network_name, "removed per-project docker network");
                Ok(())
            }
            Err(e) => match DockerErrorKind::from_bollard_error(&e) {
                DockerErrorKind::NotFound => {
                    tracing::debug!(network = %network_name, "network already gone");
                    Ok(())
                }
                _ => Err(e.into()),
            },
        }
    }

    /// Remove a Docker named volume (ignores 404), clearing leftover transfer helpers that hold it.
    pub async fn remove_volume(&self, name: &str) -> anyhow::Result<()> {
        self.unpin_volume(name).await;
        match self.docker.remove_volume(name, None::<RemoveVolumeOptions>).await {
            Ok(_) => {
                tracing::info!(volume = %name, "removed docker volume");
                Ok(())
            }
            Err(e) => match DockerErrorKind::from_bollard_error(&e) {
                DockerErrorKind::NotFound => {
                    tracing::debug!(volume = %name, "volume already gone");
                    Ok(())
                }
                _ => Err(e.into()),
            },
        }
    }

    /// Remove a volume by its scoped name, handling Docker volumes, relative bind mounts,
    /// and absolute bind mounts appropriately.
    pub async fn remove_volume_by_name(&self, scoped_name: &str) -> anyhow::Result<()> {
        match classify_volume(scoped_name) {
            VolumeKind::DockerVolume => self.remove_volume(scoped_name).await,
            VolumeKind::RelativeBindMount => {
                let path = relative_bind_host_path(scoped_name);
                if path.exists() {
                    tokio::fs::remove_dir_all(&path).await?;
                    tracing::info!(path = %path.display(), "removed bind mount directory");
                }
                Ok(())
            }
            VolumeKind::AbsoluteBindMount => {
                tracing::debug!(path = %scoped_name, "skipping absolute bind mount");
                Ok(())
            }
        }
    }

    /// Connect a running container to a Docker network (idempotent).
    ///
    /// The network never becomes the container's gateway (Docker 28+). Docker sends published
    /// ports through the gateway network and otherwise picks it by name, so attaching or removing
    /// `litebin-blog` would cut every open connection to Caddy, even the request asking for it.
    pub async fn connect_container_to_network(&self, container_name: &str, network_name: &str) -> anyhow::Result<()> {
        let config = NetworkConnectRequest {
            container: container_name.to_string(),
            endpoint_config: Some(EndpointSettings {
                gw_priority: Some(PROJECT_NETWORK_GW_PRIORITY),
                ..Default::default()
            }),
        };

        match self.docker.connect_network(network_name, config).await {
            Ok(_) => {
                tracing::info!(
                    container = %container_name,
                    network = %network_name,
                    "connected container to network"
                );
                Ok(())
            }
            Err(e) => match DockerErrorKind::from_bollard_error(&e) {
                DockerErrorKind::Forbidden => {
                    tracing::debug!(
                        container = %container_name,
                        network = %network_name,
                        "container already on network"
                    );
                    Ok(())
                }
                _ => Err(e.into()),
            },
        }
    }

    /// Returns total host memory in bytes as reported by Docker info.
    pub async fn system_memory(&self) -> anyhow::Result<i64> {
        let info = self.docker.info().await?;
        Ok(info.mem_total.unwrap_or(0))
    }

    /// Returns (cpu_cores, now_timestamp) from Docker info.
    pub async fn system_info(&self) -> anyhow::Result<(f64, i64)> {
        let info = self.docker.info().await?;
        let cpu = info.ncpu.unwrap_or(0) as f64;
        let now = chrono::Utc::now().timestamp();
        Ok((cpu, now))
    }

    /// Get container resource stats (CPU %, memory).
    /// CPU is computed as a delta between the current reading and the previous
    /// cached reading (per container_id). Returns 0% on the first call for a
    /// container since there is no previous sample to diff against.
    pub async fn container_stats(&self, container_id: &str) -> anyhow::Result<ContainerStats> {
        let stats = self
            .docker
            .stats(container_id, Some(StatsOptions { stream: false, one_shot: true }))
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("no stats returned"))??;

        // CPU usage % — compute delta from cached previous sample
        let cpu_stats = stats.cpu_stats.unwrap_or_default();
        let cpu_usage = cpu_stats.cpu_usage.unwrap_or_default();
        let current_total = cpu_usage.total_usage.unwrap_or(0);
        let current_system = cpu_stats.system_cpu_usage.unwrap_or(0);
        let num_cpus = cpu_stats.online_cpus.unwrap_or(1) as f64;

        // Read and update cached sample
        let cpu_percent = {
            let mut samples = sync::lock(&self.cpu_samples);
            let prev = samples.get(container_id).cloned();
            samples.insert(
                container_id.to_string(),
                CpuSample { total_usage: current_total, system_cpu_usage: current_system },
            );

            if let Some(prev) = prev {
                let cpu_delta = current_total as f64 - prev.total_usage as f64;
                let system_delta = current_system as f64 - prev.system_cpu_usage as f64;
                if cpu_delta >= 0.0 && system_delta > 0.0 { (cpu_delta / system_delta) * num_cpus * 100.0 } else { 0.0 }
            } else {
                0.0 // First reading — no previous sample to diff against
            }
        };

        // Memory (subtract cache to match `docker stats`)
        let memory_stats = stats.memory_stats.unwrap_or_default();
        let cache = memory_stats.stats.as_ref().and_then(|s| s.get("inactive_file").copied()).unwrap_or(0);
        let memory_usage = memory_stats.usage.unwrap_or(0).saturating_sub(cache);
        let memory_limit = memory_stats.limit.unwrap_or(0);

        Ok(ContainerStats { cpu_percent: (cpu_percent * 100.0).round() / 100.0, memory_usage, memory_limit })
    }

    /// Get container disk usage (writable layer + rootfs)
    pub async fn disk_usage(&self, container_id: &str) -> anyhow::Result<DiskUsage> {
        let opts = bollard::query_parameters::InspectContainerOptions { size: true };
        let info = self.docker.inspect_container(container_id, Some(opts)).await?;
        let size_rw = info.size_rw.unwrap_or(0) as u64;
        let size_root_fs = info.size_root_fs.unwrap_or(0) as u64;
        let cpu_limit =
            info.host_config.and_then(|h| h.nano_cpus).filter(|&n| n > 0).map(|n| n as f64 / 1_000_000_000.0);
        Ok(DiskUsage { size_rw, size_root_fs, cpu_limit })
    }

    /// Anonymous volume names (random Docker hashes) attached to a container.
    pub async fn anonymous_volume_names(&self, container_id: &str) -> anyhow::Result<Vec<String>> {
        let info = self.docker.inspect_container(container_id, None).await?;
        Ok(info
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.typ == Some(bollard::models::MountPointTypeEnum::VOLUME))
            .filter_map(|m| m.name)
            .filter(|n| !n.starts_with("litebin_"))
            .collect())
    }

    /// On-disk size of a Docker named volume in bytes (`du -sb` via busybox —
    /// Docker has no native volume-size API).
    pub async fn volume_usage_bytes(&self, volume: &str) -> anyhow::Result<u64> {
        use bollard::models::{ContainerCreateBody, HostConfig};
        use bollard::query_parameters::{
            CreateContainerOptions, LogsOptions, StartContainerOptions, WaitContainerOptions,
        };
        use futures_util::StreamExt;

        self.pull_image_with_opts(super::transfer::TRANSFER_TOOL_IMAGE, false).await?;
        self.reap_du_strays().await;
        let name = format!("l8b-du-{:x}", rand::random::<u64>());
        let config = ContainerCreateBody {
            image: Some(super::transfer::TRANSFER_TOOL_IMAGE.to_string()),
            cmd: Some(vec!["du".to_string(), "-sb".to_string(), "/volume".to_string()]),
            host_config: Some(HostConfig {
                binds: Some(vec![format!("{volume}:/volume:ro")]),
                cap_drop: Some(vec!["ALL".to_string()]),
                cap_add: Some(vec!["DAC_READ_SEARCH".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(128 * 1024 * 1024),
                nano_cpus: Some(500_000_000),
                ..Default::default()
            }),
            open_stdin: Some(false),
            tty: Some(false),
            ..Default::default()
        };
        let options = CreateContainerOptions { name: Some(name.clone()), platform: String::new() };
        let _ = self.docker.create_container(Some(options), config).await?;

        let outcome = async {
            self.docker.start_container(&name, None::<StartContainerOptions>).await?;
            let mut wait = Box::pin(self.docker.wait_container(&name, None::<WaitContainerOptions>));
            if let Some(res) = wait.next().await {
                res?;
            }
            let logs_options = LogsOptions { stdout: true, stderr: true, tail: "5".to_string(), ..Default::default() };
            let mut log_stream = self.docker.logs(&name, Some(logs_options));
            let mut out = String::new();
            let mut err_out = String::new();
            while let Some(chunk) = log_stream.next().await {
                match chunk? {
                    bollard::container::LogOutput::StdOut { message } => {
                        out.push_str(&String::from_utf8_lossy(&message));
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        err_out.push_str(&String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }
            out.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).ok_or_else(|| {
                anyhow::anyhow!("unparseable du output: {:?} (stderr: {:?})", out.trim(), err_out.trim())
            })
        }
        .await;

        // Remove by exact name — remove_by_name() wraps ids in a `litebin-` prefix and would no-op here.
        let _ = self
            .docker
            .remove_container(&name, Some(RemoveContainerOptions { force: true, ..Default::default() }))
            .await;
        outcome
    }

    /// Remove leftover `l8b-du-*` probe containers (any non-running state —
    /// running ones are in-flight measurements from this process).
    async fn reap_du_strays(&self) {
        let filters = HashMap::from([("name".to_string(), vec!["l8b-du-".to_string()])]);
        let options = ListContainersOptions { all: true, filters: Some(filters), ..Default::default() };
        let Ok(containers) = self.docker.list_containers(Some(options)).await else { return };
        for container in containers {
            if container.state == Some(ContainerSummaryStateEnum::RUNNING) {
                continue;
            }
            if let Some(id) = container.id {
                let _ = self
                    .docker
                    .remove_container(&id, Some(RemoveContainerOptions { force: true, ..Default::default() }))
                    .await;
            }
        }
    }

    /// Load a Docker image from a tar stream (output of `docker save`).
    /// Load a docker-save tar; returns the refs/IDs the daemon reports loading
    /// ("Loaded image ID: sha256:…" / "Loaded image: tag").
    pub async fn load_image<S, E>(&self, tar_stream: S) -> anyhow::Result<Vec<String>>
    where
        S: futures_util::Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + Unpin + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>> + std::fmt::Display + 'static,
    {
        let mut import_stream = self.docker.import_image_stream(ImportImageOptions::default(), tar_stream, None);

        let mut loaded = Vec::new();
        while let Some(result) = import_stream.next().await {
            let msg = result.map_err(|e| anyhow::anyhow!("docker image load failed: {e}"))?;
            if let Some(text) = msg.stream.as_deref() {
                let text = text.trim();
                if let Some(rest) =
                    text.strip_prefix("Loaded image ID: ").or_else(|| text.strip_prefix("Loaded image: "))
                {
                    let r = rest.trim();
                    if !r.is_empty() {
                        loaded.push(r.to_string());
                    }
                }
            }
            if let Some(detail) = msg.error_detail.as_ref()
                && let Some(err) = detail.message.as_deref()
            {
                return Err(anyhow::anyhow!("docker image load failed: {err}"));
            }
        }

        tracing::info!(refs = ?loaded, "image loaded");
        Ok(loaded)
    }

    /// Inspect an image and return its actual image ID as known by Docker.
    /// Use a tag (e.g. "l8b/app:latest") to resolve to the correct ID,
    /// which may differ from the local config digest for OCI format images.
    pub async fn inspect_image_id(&self, image_ref: &str) -> anyhow::Result<String> {
        let info =
            self.docker.inspect_image(image_ref).await.map_err(|e| anyhow::anyhow!("image inspect failed: {e}"))?;
        info.id.ok_or_else(|| anyhow::anyhow!("image inspect returned no id"))
    }

    /// Load an assembled image tar and return Docker's resolved image ID.
    /// Checks any IDs/tags reported by `docker load` first (containerd-backed Docker
    /// may register OCI archives under the manifest digest rather than `config_digest`).
    pub async fn load_partial_image(&self, tar_path: &std::path::Path, config_digest: &str) -> anyhow::Result<String> {
        let loaded = self.load_image(crate::upload::file_stream(tar_path.to_path_buf())).await?;
        for candidate in &loaded {
            if let Ok(id) = self.inspect_image_id(candidate).await {
                return Ok(id);
            }
        }
        self.inspect_image_id(config_digest).await.map_err(|e| {
            anyhow::anyhow!(
                "loaded image could not be resolved (load reported {loaded:?}, config {config_digest}): {e}"
            )
        })
    }

    /// Load an image tar that leaves out layers the containerd image store should already
    /// have. `None` when it doesn't have them all; nothing of the attempt is kept then.
    pub async fn load_without_known_layers(
        &self,
        tar_path: &std::path::Path,
        config_digest: &str,
    ) -> anyhow::Result<Option<String>> {
        let id = self.load_partial_image(tar_path, config_digest).await?;
        // Docker accepts the image even when a layer is missing, so ask whether it is whole.
        if self.has_all_content(&id).await? {
            return Ok(Some(id));
        }
        self.docker.remove_image(&id, None::<RemoveImageOptions>, None).await?;
        Ok(None)
    }

    /// Whether Docker keeps images in the containerd store (the default since Docker 29).
    pub async fn uses_containerd_store(&self) -> bool {
        let status = self.docker.info().await.ok().and_then(|info| info.driver_status).unwrap_or_default();
        status.iter().flatten().any(|value| value == "io.containerd.snapshotter.v1")
    }

    /// Whether the containerd image store holds every blob of an image. False when Docker
    /// doesn't say (API older than 1.47).
    async fn has_all_content(&self, image_id: &str) -> anyhow::Result<bool> {
        let options = ListImagesOptions { all: true, manifests: true, ..Default::default() };
        let images = self.docker.list_images(Some(options)).await?;
        let manifests = images.into_iter().find(|img| img.id == image_id).and_then(|img| img.manifests);
        Ok(manifests.is_some_and(|m| !m.is_empty() && m.iter().all(|m| m.available)))
    }

    /// Point `target` (`repo[:tag]`) at `image_ref` (ID or existing ref).
    pub async fn tag_image(&self, image_ref: &str, target: &str) -> anyhow::Result<()> {
        let (repo, tag) = split_repo_tag(target);
        self.docker
            .tag_image(image_ref, Some(TagImageOptionsBuilder::new().repo(repo).tag(tag).build()))
            .await
            .map_err(|e| anyhow::anyhow!("docker tag {image_ref} -> {target} failed: {e}"))
    }

    /// Inspect an image and return its configured user (from Dockerfile USER directive).
    /// Returns None if the image has no USER or on any error (image not found, etc.).
    pub async fn inspect_image_user(&self, image_ref: &str) -> Option<String> {
        let info = self.docker.inspect_image(image_ref).await.ok()?;
        info.config?.user
    }

    /// Inspect an image and return its `ENV` (`KEY=VALUE` lines) — the base
    /// for separating user-set container env from image-inherited. `None` on
    /// any error or when the image has no env.
    pub async fn inspect_image_env(&self, image_ref: &str) -> Option<Vec<String>> {
        let info = self.docker.inspect_image(image_ref).await.ok()?;
        info.config?.env
    }

    /// Image ID and ordered layer diffIDs (`RootFS.Layers`, bottom → top).
    pub async fn inspect_image_layers(&self, image_ref: &str) -> anyhow::Result<(String, Vec<String>)> {
        let info =
            self.docker.inspect_image(image_ref).await.map_err(|e| anyhow::anyhow!("image inspect failed: {e}"))?;
        let id = info.id.ok_or_else(|| anyhow::anyhow!("image inspect returned no id"))?;
        let layers = info.root_fs.and_then(|r| r.layers).unwrap_or_default();
        Ok((id, layers))
    }

    /// Union of layer diffIDs across every image in the local Docker store, sorted.
    pub async fn node_layer_inventory(&self) -> anyhow::Result<Vec<String>> {
        let images = self.docker.list_images(Some(ListImagesOptions::default())).await?;
        let mut set = std::collections::BTreeSet::new();
        for img in &images {
            match self.docker.inspect_image(&img.id).await {
                Ok(info) => {
                    if let Some(layers) = info.root_fs.and_then(|r| r.layers) {
                        set.extend(layers);
                    }
                }
                Err(e) => tracing::debug!(image = %img.id, error = %e, "layer inventory: inspect failed"),
            }
        }
        Ok(set.into_iter().collect())
    }

    /// Populate `blobstore` with any layer `diffID`s the image needs that were
    /// not uploaded (because they already exist in this node's Docker image store).
    pub async fn hydrate_layers_to_blobstore(
        &self,
        blobstore: &std::path::Path,
        manifest_digest: &str,
    ) -> anyhow::Result<()> {
        use std::collections::HashSet;
        use tokio::io::AsyncWriteExt;

        let missing = crate::image_layout::missing_layer_diff_ids(blobstore, manifest_digest)?;
        if missing.is_empty() {
            return Ok(());
        }
        let mut remaining: HashSet<String> = missing.into_iter().collect();

        let images = self.docker.list_images(Some(ListImagesOptions::default())).await?;
        let mut candidates: Vec<(String, HashSet<String>)> = Vec::new();
        for img in &images {
            if let Ok(info) = self.docker.inspect_image(&img.id).await
                && let Some(layers) = info.root_fs.and_then(|r| r.layers)
            {
                let matching: HashSet<String> = layers.into_iter().filter(|l| remaining.contains(l)).collect();
                if !matching.is_empty() {
                    candidates.push((img.id.clone(), matching));
                }
            }
        }

        // Greedy set cover: pull the fewest local images needed to cover all cached layers.
        let mut plan: Vec<(String, HashSet<String>)> = Vec::new();
        while !remaining.is_empty() {
            let best_idx = candidates
                .iter()
                .enumerate()
                .max_by_key(|(_, (_, set))| set.intersection(&remaining).count())
                .map(|(i, _)| i);
            let Some(idx) = best_idx else {
                break;
            };
            let (image_id, set) = candidates.swap_remove(idx);
            let covered: HashSet<String> = set.intersection(&remaining).cloned().collect();
            if covered.is_empty() {
                break;
            }
            for layer in &covered {
                remaining.remove(layer);
            }
            plan.push((image_id, covered));
        }

        if !remaining.is_empty() {
            anyhow::bail!("cached layer(s) no longer present on node: {:?}", remaining);
        }

        tokio::fs::create_dir_all(blobstore).await?;
        for (image_id, wanted) in plan {
            let tmp_tar = blobstore.join(format!("hydrate-{:016x}.tar", rand::random::<u64>()));
            let mut file = tokio::fs::File::create(&tmp_tar).await?;
            let mut stream = self.docker.export_image(&image_id);
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|e| anyhow::anyhow!("export image {image_id} failed: {e}"))?;
                file.write_all(&bytes).await?;
            }
            file.flush().await?;
            drop(file);

            let tar_c = tmp_tar.clone();
            let store_c = blobstore.to_path_buf();
            let res = tokio::task::spawn_blocking(move || {
                crate::image_layout::extract_layers_from_save_tar(&tar_c, &wanted, &store_c)
            })
            .await;
            let _ = tokio::fs::remove_file(&tmp_tar).await;
            res??;
        }
        Ok(())
    }

    /// Compute image statistics: dangling count/size, in-use count/size, total.
    /// A "dangling" image is one with no repo tags (untagged).
    pub async fn image_stats(&self) -> crate::types::ImageStats {
        let images = match self.docker.list_images(Some(ListImagesOptions::default())).await {
            Ok(imgs) => imgs,
            Err(e) => {
                tracing::warn!(error = %e, "failed to list images");
                return crate::types::ImageStats::default();
            }
        };

        let mut dangling_count = 0u64;
        let mut dangling_size = 0u64;
        let mut in_use_count = 0u64;
        let mut in_use_size = 0u64;

        for img in &images {
            let is_dangling = img.repo_tags.is_empty();
            let size = img.size as u64;

            if is_dangling {
                dangling_count += 1;
                dangling_size += size;
            } else {
                in_use_count += 1;
                in_use_size += size;
            }
        }

        crate::types::ImageStats {
            dangling_count,
            dangling_size,
            in_use_count,
            in_use_size,
            total_count: dangling_count + in_use_count,
            total_size: dangling_size + in_use_size,
        }
    }

    /// Remove an image by ID or tag if it is not used by any container.
    /// Returns true if the image was removed, false if still in use or not found.
    ///
    /// Scans all containers (running AND stopped) rather than `ImageSummary.containers`,
    /// which is reported as -1 by daemons negotiating an API version below 1.41.
    /// Project-metadata reference checks live in the orchestrator.
    pub async fn remove_unused_image(&self, image_ref: &str) -> anyhow::Result<bool> {
        // List all images to find the matching one
        let images = self.docker.list_images(Some(ListImagesOptions::default())).await?;

        let mut target_id: Option<String> = None;

        for img in &images {
            // Check by ID prefix match or repo tag match
            let matches = img.id.starts_with(image_ref)
                || img.repo_tags.iter().any(|t| t == image_ref)
                || img.repo_digests.iter().any(|d| d == image_ref);

            if matches {
                target_id = Some(img.id.clone());
            }
        }

        let Some(id) = target_id else {
            tracing::debug!(image = %image_ref, "image not found, nothing to remove");
            return Ok(false);
        };

        // Fail-safe: can't verify usage, don't remove.
        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions { all: true, ..Default::default() }))
            .await
            .map_err(|e| anyhow::anyhow!("cannot verify container usage for image removal: {e}"))?;

        let id_digest = id.trim_start_matches("sha256:");
        let in_use = containers.iter().any(|c| {
            let matches_image_id = c.image_id.as_deref().is_some_and(|v| v.trim_start_matches("sha256:") == id_digest);
            // Fallback for daemons that don't populate ImageID.
            let matches_ref = c.image.as_deref().is_some_and(|v| v == image_ref);
            matches_image_id || matches_ref
        });
        if in_use {
            tracing::debug!(image = %image_ref, "image still in use by containers, skipping removal");
            return Ok(false);
        }

        let opts = RemoveImageOptions::default();
        match self.docker.remove_image(&id, Some(opts), None).await {
            Ok(_) => {
                tracing::info!(image = %image_ref, "unused image removed");
                Ok(true)
            }
            Err(e) => match DockerErrorKind::from_bollard_error(&e) {
                DockerErrorKind::NotFound => {
                    tracing::debug!(image = %image_ref, "image already gone");
                    Ok(false)
                }
                _ => Err(e.into()),
            },
        }
    }

    /// Prune all dangling (untagged and unused) images. Returns bytes reclaimed.
    pub async fn prune_dangling_images(&self) -> anyhow::Result<u64> {
        let opts = PruneImagesOptions::default();
        let result = self.docker.prune_images(Some(opts)).await?;
        let reclaimed = result.space_reclaimed.unwrap_or(0) as u64;
        tracing::info!(reclaimed_bytes = reclaimed, "pruned dangling images");
        Ok(reclaimed)
    }
}

#[cfg(test)]
mod tests {
    use super::split_repo_tag;

    #[test]
    fn bare_ref_defaults_to_latest() {
        assert_eq!(split_repo_tag("l8b/test1-frontend"), ("l8b/test1-frontend", "latest"));
    }

    #[test]
    fn explicit_tag_is_kept() {
        assert_eq!(split_repo_tag("l8b/app:v2"), ("l8b/app", "v2"));
    }

    #[test]
    fn registry_port_colon_is_not_a_tag() {
        assert_eq!(split_repo_tag("localhost:5000/app"), ("localhost:5000/app", "latest"));
        assert_eq!(split_repo_tag("localhost:5000/app:v3"), ("localhost:5000/app", "v3"));
    }
}
