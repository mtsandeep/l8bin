use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bollard::Docker;
use serde::{Deserialize, Serialize};

use crate::sync;

mod backup;
mod container;
mod image;
pub(crate) use image::split_repo_tag;
mod scan;
mod transfer;

#[cfg(test)]
mod tests;

pub use backup::*;
#[allow(unused_imports)]
pub use container::*;
#[allow(unused_imports)]
pub use image::*;
pub use scan::user_env_from_inspect;
pub use transfer::*;

/// Returns true if `dir` looks like a Windows host path (backslash or drive prefix).
pub fn is_windows_install_dir(dir: &str) -> bool {
    dir.contains('\\') || dir.as_bytes().get(1) == Some(&b':')
}

/// Classification of a bollard::Error for control-flow decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerErrorKind {
    /// HTTP 404 — resource does not exist (network, volume, container, image).
    NotFound,
    /// HTTP 409 — conflict (e.g., container name already in use).
    Conflict,
    /// HTTP 403 — forbidden (e.g., container already connected to network).
    Forbidden,
    /// HTTP 400 — bad request.
    BadRequest,
    /// Timeout / HTTP 408 or 504.
    Timeout,
    /// Connection/IO errors — Docker daemon unreachable.
    Connection,
    /// Any other error.
    Other,
}

impl DockerErrorKind {
    /// Classify a bollard::Error by matching on its variant structure
    pub fn from_bollard_error(e: &bollard::errors::Error) -> Self {
        match e {
            bollard::errors::Error::DockerResponseServerError { status_code, .. } => match *status_code {
                404 => Self::NotFound,
                409 => Self::Conflict,
                403 => Self::Forbidden,
                400 => Self::BadRequest,
                408 | 504 => Self::Timeout,
                _ => Self::Other,
            },
            bollard::errors::Error::IOError { .. } | bollard::errors::Error::HyperResponseError { .. } => {
                Self::Connection
            }
            bollard::errors::Error::RequestTimeoutError => Self::Timeout,
            _ => Self::Other,
        }
    }

    /// Classify an anyhow::Error by downcasting to bollard::Error.
    /// Falls back to `Other` if the error chain doesn't contain a bollard::Error.
    pub fn from_anyhow(err: &anyhow::Error) -> Self {
        err.downcast_ref::<bollard::errors::Error>().map(Self::from_bollard_error).unwrap_or(Self::Other)
    }
}

/// Cached CPU stats sample for computing deltas between readings.
#[derive(Clone)]
pub(crate) struct CpuSample {
    pub(crate) total_usage: u64,
    pub(crate) system_cpu_usage: u64,
}

pub struct DockerManager {
    pub(crate) docker: Docker,
    pub(crate) network: String,
    pub(crate) memory_limit: Arc<AtomicI64>,
    pub(crate) cpu_limit: Arc<AtomicU64>, // f64 stored as bits
    /// Host-side path for the projects directory (detected via self-inspection).
    /// Used to translate `projects/...` bind mount paths to host paths.
    pub(crate) host_projects_dir: Option<String>,
    /// Cached CPU stat samples per container_id for delta computation.
    pub(crate) cpu_samples: Arc<Mutex<HashMap<String, CpuSample>>>,
    /// Registry pull state: configured registries, credentials, mirror chains
    /// (orchestrator: from the `registries` table; agents: from deploy requests).
    pub(crate) registry_state: Arc<std::sync::RwLock<crate::registry::RegistryState>>,
    /// Original image name → winning pull reference (mirrors rewrite names).
    /// Container creation consults this so containers use the reference the
    /// image actually exists under locally.
    pub(crate) resolved_refs: Arc<std::sync::RwLock<HashMap<String, String>>>,
    /// Hostnames mapped to the host gateway in every created project container
    /// (`<alias>:host-gateway` extra_hosts entries). Empty = no injection.
    pub(crate) host_aliases: Arc<std::sync::RwLock<Vec<String>>>,
    /// When set (and the resolver is healthy), set HostConfig.dns on every
    /// created project container — first entry = split-DNS resolver, rest = fallbacks.
    pub(crate) dns_servers: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    /// Health gate for `dns_servers` — flipped by the owning binary's monitor;
    /// a dead resolver is never baked into new containers.
    pub(crate) split_dns_healthy: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerHostInfo {
    pub rootless: Option<bool>,
}

pub fn security_options_are_rootless(options: Option<&[String]>) -> Option<bool> {
    options.map(|values| {
        values.iter().any(|value| {
            let value = value.to_ascii_lowercase();
            value == "rootless" || value.contains("name=rootless")
        })
    })
}

pub fn require_host_network_eligible(rootless: Option<bool>, protocol_version: Option<i64>) -> anyhow::Result<()> {
    if protocol_version.is_none_or(|version| version < 3) {
        anyhow::bail!("host networking requires agent protocol version 3 or newer");
    }
    if rootless != Some(false) {
        anyhow::bail!("host networking requires rootful Docker (rootless state is unknown or enabled)");
    }
    Ok(())
}

impl Clone for DockerManager {
    fn clone(&self) -> Self {
        Self {
            docker: self.docker.clone(),
            network: self.network.clone(),
            memory_limit: Arc::clone(&self.memory_limit),
            cpu_limit: Arc::clone(&self.cpu_limit),
            host_projects_dir: self.host_projects_dir.clone(),
            cpu_samples: Arc::clone(&self.cpu_samples),
            registry_state: Arc::clone(&self.registry_state),
            resolved_refs: Arc::clone(&self.resolved_refs),
            host_aliases: Arc::clone(&self.host_aliases),
            dns_servers: Arc::clone(&self.dns_servers),
            split_dns_healthy: Arc::clone(&self.split_dns_healthy),
        }
    }
}

impl DockerManager {
    pub async fn host_info(&self) -> anyhow::Result<DockerHostInfo> {
        let info = self.docker.info().await?;
        Ok(DockerHostInfo { rootless: security_options_are_rootless(info.security_options.as_deref()) })
    }
    pub fn new(network: String, memory_limit: i64, cpu_limit: f64) -> anyhow::Result<Self> {
        let docker = Docker::connect_with_socket_defaults()?;
        Ok(Self {
            docker,
            network,
            memory_limit: Arc::new(AtomicI64::new(memory_limit)),
            cpu_limit: Arc::new(AtomicU64::new(cpu_limit.to_bits())),
            host_projects_dir: None,
            cpu_samples: Arc::new(Mutex::new(HashMap::new())),
            registry_state: Arc::new(std::sync::RwLock::new(crate::registry::RegistryState::default())),
            resolved_refs: Arc::new(std::sync::RwLock::new(HashMap::new())),
            host_aliases: Arc::new(std::sync::RwLock::new(Vec::new())),
            dns_servers: Arc::new(std::sync::RwLock::new(None)),
            split_dns_healthy: Arc::new(AtomicBool::new(true)),
        })
    }

    /// Create a DockerManager without connecting to the Docker socket — for use in tests only.
    pub fn new_for_tests() -> Self {
        Self::new_for_tests_at("http://127.0.0.1:1")
    }

    /// [`Self::new_for_tests`] talking to a stub Docker API at `url`.
    pub fn new_for_tests_at(url: &str) -> Self {
        #[allow(clippy::expect_used)] // tests pass a valid URL
        let docker = Docker::connect_with_http(url, 4, bollard::API_DEFAULT_VERSION).expect("http docker client");
        Self {
            docker,
            network: "test".to_string(),
            memory_limit: Arc::new(AtomicI64::new(0)),
            cpu_limit: Arc::new(AtomicU64::new(0.0_f64.to_bits())),
            host_projects_dir: None,
            cpu_samples: Arc::new(Mutex::new(HashMap::new())),
            registry_state: Arc::new(std::sync::RwLock::new(crate::registry::RegistryState::default())),
            resolved_refs: Arc::new(std::sync::RwLock::new(HashMap::new())),
            host_aliases: Arc::new(std::sync::RwLock::new(Vec::new())),
            dns_servers: Arc::new(std::sync::RwLock::new(None)),
            split_dns_healthy: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Set the hostnames mapped to the host gateway in created project containers.
    /// Refreshable at runtime (e.g. after a platform domain change).
    pub fn set_host_aliases(&self, aliases: Vec<String>) {
        *sync::write(&self.host_aliases) = aliases;
    }

    pub fn host_aliases(&self) -> Vec<String> {
        sync::read(&self.host_aliases).clone()
    }

    /// Configure the per-container DNS server list (split-DNS resolver first,
    /// fallbacks after). `None` disables injection.
    pub fn set_dns_servers(&self, servers: Option<Vec<String>>) {
        *sync::write(&self.dns_servers) = servers;
    }

    /// Servers to inject right now: `Some` only when configured and the
    /// resolver health gate is open.
    pub fn effective_dns_servers(&self) -> Option<Vec<String>> {
        let servers = sync::read(&self.dns_servers).clone()?;
        self.split_dns_healthy.load(Ordering::Relaxed).then_some(servers)
    }

    /// Health gate for the split-DNS resolver — closed by the owning binary's
    /// monitor while the resolver is unreachable, so no new container bakes a
    /// dead nameserver.
    pub fn set_split_dns_healthy(&self, healthy: bool) {
        self.split_dns_healthy.store(healthy, Ordering::Relaxed);
    }

    /// Detect the host-side path for the projects directory by inspecting this
    /// container's own mount information via the Docker API. This allows bind
    /// mount sources (which Docker resolves on the host) to use the correct
    /// host path instead of the relative `projects/...` path.
    pub async fn detect_host_projects_dir(&mut self) {
        let hostname = match std::fs::read_to_string("/etc/hostname") {
            Ok(h) => h.trim().to_string(),
            Err(_) => return,
        };

        let inspect = match self.docker.inspect_container(&hostname, None).await {
            Ok(i) => i,
            Err(e) => {
                tracing::debug!("could not inspect own container for host path detection: {e}");
                return;
            }
        };

        if let Some(mounts) = inspect.mounts {
            for mount in mounts {
                if mount.destination.as_deref() == Some("/app/projects") {
                    if let Some(source) = mount.source {
                        tracing::info!(host_projects_dir = %source, "detected host projects directory");
                        self.host_projects_dir = Some(source);
                    }
                    return;
                }
            }
        }
        tracing::debug!("no /app/projects mount found on this container");
    }

    /// Detect the host-side LiteBin install directory by inspecting the
    /// container's compose working_dir label or `/app/projects` bind mount.
    pub async fn self_install_dir(&self, container_name: &str) -> Option<String> {
        let target = if self.docker.inspect_container(container_name, None).await.is_ok() {
            container_name.to_string()
        } else {
            std::fs::read_to_string("/etc/hostname").ok()?.trim().to_string()
        };
        let inspect = self.docker.inspect_container(&target, None).await.ok()?;
        if let Some(dir) = inspect
            .config
            .as_ref()
            .and_then(|c| c.labels.as_ref())
            .and_then(|l| l.get("com.docker.compose.project.working_dir"))
            .filter(|s| !s.is_empty())
        {
            return Some(dir.clone());
        }
        if let Some(mounts) = inspect.mounts {
            for mount in mounts {
                if mount.destination.as_deref() == Some("/app/projects")
                    && let Some(source) = mount.source
                    && let Some(base) = source.strip_suffix("/projects").or_else(|| source.strip_suffix("\\projects"))
                {
                    return Some(base.to_string());
                }
            }
        }
        None
    }

    /// Spawn a detached `docker:cli` helper container that runs `install.sh update`
    /// non-interactively against `install_dir` on the host.
    /// When `no_restart` is true, sets `L8B_NO_RESTART=1` so the update is downloaded
    /// and staged without restarting the running containers.
    /// Runs as container root on the bind-mounted install dir; the script restores the
    /// dir's original owner on exit so its output stays user-owned.
    pub async fn spawn_updater_helper(
        &self,
        helper_name: &str,
        install_dir: &str,
        no_restart: bool,
    ) -> anyhow::Result<()> {
        use bollard::models::{ContainerCreateBody, HostConfig};
        use bollard::query_parameters::{
            CreateContainerOptions, CreateImageOptions, RemoveContainerOptions, StartContainerOptions,
        };
        use futures_util::TryStreamExt;

        let image = "docker:cli";
        if self.docker.inspect_image(image).await.is_err() {
            let opts = CreateImageOptions { from_image: Some(image.to_string()), ..Default::default() };
            let mut stream = self.docker.create_image(Some(opts), None, None);
            while let Some(info) = stream.try_next().await? {
                if let Some(err) = info.error_detail.and_then(|e| e.message) {
                    anyhow::bail!("failed to pull {image}: {err}");
                }
            }
        }

        if self.is_updater_running(helper_name).await {
            anyhow::bail!("update already in progress");
        }

        let _ = self
            .docker
            .remove_container(helper_name, Some(RemoveContainerOptions { force: true, ..Default::default() }))
            .await;

        let script = format!(
            "if [ -f \"$L8B_DIR/Cargo.toml\" ]; then echo 'source checkout detected — update with git pull && docker compose up -d --build' >&2; exit 1; fi; \
             owner=$(stat -c '%u:%g' \"$L8B_DIR\" 2>/dev/null || true); \
             apk add --no-cache bash curl tar unzip ca-certificates >/dev/null 2>&1 && curl -fsSL {} | bash -s update; \
             rc=$?; \
             if [ -n \"$owner\" ] && [ \"$owner\" != \"0:0\" ]; then chown -R \"$owner\" \"$L8B_DIR\" 2>/dev/null || true; fi; \
             exit $rc",
            crate::version::INSTALL_URL
        );
        let mut env = vec!["L8B_YES=1".to_string(), format!("L8B_DIR={install_dir}")];
        if no_restart {
            env.push("L8B_NO_RESTART=1".to_string());
        }
        let body = ContainerCreateBody {
            image: Some(image.to_string()),
            cmd: Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()]),
            env: Some(env),
            labels: Some(std::collections::HashMap::from([("litebin.sidecar".to_string(), "updater".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    "/var/run/docker.sock:/var/run/docker.sock".to_string(),
                    format!("{install_dir}:{install_dir}"),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions { name: Some(helper_name.to_string()), ..Default::default() }),
                body,
            )
            .await?;

        self.docker.start_container(&created.id, None::<StartContainerOptions>).await?;
        Ok(())
    }

    /// Return true when `updater_name` exists and is currently running.
    pub async fn is_updater_running(&self, updater_name: &str) -> bool {
        self.docker
            .inspect_container(updater_name, None)
            .await
            .ok()
            .and_then(|c| c.state)
            .and_then(|s| s.running)
            .unwrap_or(false)
    }

    /// True when a successful `updater_name` run staged files that the running
    /// `service_name` container predates — an update is waiting for a restart.
    /// An apply recreates the service *during* the run, making its container newer
    /// than the updater's start, which does not count as pending.
    pub async fn has_pending_update(&self, updater_name: &str, service_name: &str) -> bool {
        let Ok(updater) = self.docker.inspect_container(updater_name, None).await else {
            return false;
        };
        let Some(state) = updater.state else {
            return false;
        };
        if state.running.unwrap_or(false) || state.exit_code != Some(0) {
            return false;
        }
        let Some(started_at) = state.started_at.filter(|s| !s.starts_with("0001-")) else {
            return false;
        };
        let Ok(svc) = self.docker.inspect_container(service_name, None).await else {
            return false;
        };
        let Some(created) = svc.created else {
            return false;
        };
        fn sec_ts(s: &str) -> &str {
            s.split(['.', 'Z']).next().unwrap_or("")
        }
        sec_ts(&created) < sec_ts(&started_at)
    }

    /// Strip ANSI CSI escape sequences (e.g. `\x1b[0;32m`) from container log lines.
    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Read recent log lines and running/exit state of a named container.
    pub async fn updater_container_status(
        &self,
        container_name: &str,
        tail: usize,
    ) -> anyhow::Result<(Vec<String>, bool, Option<i64>)> {
        use bollard::query_parameters::LogsOptions;
        use futures_util::TryStreamExt;

        let inspect = self.docker.inspect_container(container_name, None).await?;
        let state = inspect.state.as_ref();
        let running = state.and_then(|s| s.running).unwrap_or(false);
        let exit_code = if running { None } else { state.and_then(|s| s.exit_code) };

        let opts = LogsOptions { stdout: true, stderr: true, tail: tail.to_string(), ..Default::default() };
        let mut stream = self.docker.logs(container_name, Some(opts));
        let mut raw = String::new();
        while let Some(chunk) = stream.try_next().await? {
            raw.push_str(&chunk.to_string());
        }
        let lines = raw.lines().map(Self::strip_ansi).collect();
        Ok((lines, running, exit_code))
    }

    /// Resolve the HOST-side path of a bind mount on this container (e.g.
    /// `/app/data/exports`). Returns None when not running inside Docker, when
    /// the mount is absent, or when the source is a named volume instead of a
    /// bind (volume storage paths live under /var/lib/docker/volumes).
    pub async fn host_bind_source(&self, container_destination: &str) -> Option<String> {
        let hostname = std::fs::read_to_string("/etc/hostname").ok()?;
        let inspect = self.docker.inspect_container(hostname.trim(), None).await.ok()?;
        inspect
            .mounts?
            .into_iter()
            .find(|m| m.destination.as_deref() == Some(container_destination))
            .and_then(|m| m.source.filter(|s| !s.starts_with("/var/lib/docker/volumes")))
    }

    /// Update the default memory and CPU limits used as fallbacks
    /// when per-service limits are not specified.
    pub fn update_defaults(&self, memory_limit: i64, cpu_limit: f64) {
        tracing::info!(memory_bytes = memory_limit, cpu = cpu_limit, "updating DockerManager defaults");
        self.memory_limit.store(memory_limit, Ordering::Relaxed);
        self.cpu_limit.store(cpu_limit.to_bits(), Ordering::Relaxed);
    }

    /// Default network containers are attached to (e.g. `litebin-network`).
    pub fn network(&self) -> &str {
        &self.network
    }

    /// Translate `projects/...` paths in bind specs to host-side paths,
    /// so Docker resolves them correctly on the host.
    pub(crate) fn translate_bind_paths(&self, binds: &mut [String]) {
        if let Some(ref host_dir) = self.host_projects_dir {
            for bind in binds.iter_mut() {
                if let Some(colon_pos) = bind.find(':') {
                    let source = &bind[..colon_pos];
                    if let Some(rest) = source.strip_prefix("projects/") {
                        let new_source = format!("{}/{}", host_dir, rest);
                        *bind = format!("{}{}", new_source, &bind[colon_pos..]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod host_info_tests {
    use super::*;

    #[test]
    fn parses_rootless_security_option() {
        let values = vec!["name=seccomp,profile=default".into(), "name=rootless".into()];
        assert_eq!(security_options_are_rootless(Some(&values)), Some(true));
        assert_eq!(security_options_are_rootless(Some(&[])), Some(false));
        assert_eq!(security_options_are_rootless(None), None);
    }

    #[test]
    fn eligibility_fails_closed() {
        assert!(require_host_network_eligible(Some(false), Some(3)).is_ok());
        assert!(require_host_network_eligible(None, Some(3)).is_err());
        assert!(require_host_network_eligible(Some(true), Some(3)).is_err());
        assert!(require_host_network_eligible(Some(false), Some(2)).is_err());
    }
}

/// Info about a running litebin container, returned by `list_running_litebin_containers`.
#[derive(Debug, Clone, Serialize)]
pub struct RunningContainer {
    pub project_id: String,
    pub service_name: String,
    pub instance_id: Option<String>,
    pub container_name: String,
    pub internal_port: u16,
    pub mapped_port: u16,
}

#[derive(Debug, Serialize)]
pub struct ContainerStats {
    pub cpu_percent: f64,
    pub memory_usage: u64,
    pub memory_limit: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskUsage {
    pub size_rw: u64,           // Writable layer size (bytes written by container)
    pub size_root_fs: u64,      // Total image + writable layer
    pub cpu_limit: Option<f64>, // CPU limit from HostConfig.NanoCpus (e.g. 1.5 = 1.5 cores)
}

/// Pause between sequential background `busybox` `du` probes, scaled by host RAM
/// (500ms on `< 1 GB` hosts, 100ms on `>= 1 GB` hosts) so cold scans never
/// starve small VPSes of CPU or disk I/O.
pub fn du_probe_pause() -> Duration {
    static PAUSE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *PAUSE.get_or_init(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let total_mem_mb = sys.total_memory() / (1024 * 1024);
        if total_mem_mb > 0 && total_mem_mb < 1024 { Duration::from_millis(500) } else { Duration::from_millis(100) }
    })
}

pub fn is_port_ready(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}
