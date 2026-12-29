use std::collections::{BTreeMap, HashMap};

use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, HostConfig, ImageConfig, MountPointTypeEnum, RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptions, ListContainersOptions, LogsOptions, RemoveContainerOptions, RenameContainerOptions,
    StartContainerOptions,
};
use futures_util::StreamExt;

use crate::types::COMPOSE_FILE_NAMES;

use super::DockerManager;

/// Marks transient scan helpers; the `l8b-` name prefix is what keeps them
/// out of future scans.
const SCAN_HELPER_LABEL: &str = "litebin.scan_helper";
/// Output markers the read script emits before each file's content.
const COMPOSE_MARKER: &str = "\n__L8B_COMPOSE__\n";
const ENV_MARKER: &str = "\n__L8B_ENV__\n";
/// Override for the helper image (defaults to this process's own image — the
/// runtime images ship a shell, so no dedicated helper image is pulled).
const SCAN_HELPER_IMAGE_ENV: &str = "LITEBIN_SCAN_HELPER_IMAGE";

/// The container's restart policy in compose form — carried into the
/// reconstructed compose so a recreate keeps it. Docker's default ("no") is
/// omitted: the engine already forces `restart: no` when compose is silent.
fn restart_policy_from_inspect(inspect: &ContainerInspectResponse) -> Option<String> {
    let policy = inspect.host_config.as_ref()?.restart_policy.as_ref()?;
    match policy.name.as_ref()? {
        RestartPolicyNameEnum::ALWAYS => Some("always".to_string()),
        RestartPolicyNameEnum::UNLESS_STOPPED => Some("unless-stopped".to_string()),
        RestartPolicyNameEnum::ON_FAILURE => {
            // An absent/zero count means unlimited retries — plain `on-failure`.
            match policy.maximum_retry_count.unwrap_or(0) {
                n if n > 0 => Some(format!("on-failure:{n}")),
                _ => Some("on-failure".to_string()),
            }
        }
        _ => None,
    }
}

/// The container's `--network` mode. Only `host` matters downstream: other
/// modes (custom networks, `container:…`) are not representable in the
/// reconstruction — those containers recreate on the managed bridge.
fn network_mode_from_inspect(inspect: &ContainerInspectResponse) -> Option<String> {
    match inspect.host_config.as_ref()?.network_mode.as_deref()? {
        "host" => Some("host".to_string()),
        _ => None,
    }
}

/// `docker run` settings the reconstructed compose does not carry — listed
/// per service on the import review. Deliberately excludes what LiteBin
/// overrides for every service anyway (pids limit, log rotation, capability
/// policy): the preview's project-level Overridden finding already declares
/// those.
///
/// Flags only genuine settings: daemon-populated defaults (Memory: 0,
/// ShmSize: 64 MiB, IpcMode: "private"…) produce no notes; image-inherited
/// config is suppressed by comparing against the image's own config
/// (`image`); compose's auto-created `{project}_default` bridge is skipped
/// (LiteBin's managed network replaces it). When the image config is
/// unavailable the image-inherited fields stay silent rather than guessing.
fn uncaptured_settings_from_inspect(
    inspect: &ContainerInspectResponse,
    image: Option<&ImageConfig>,
    compose_project: Option<&str>,
) -> Vec<String> {
    let mut notes = Vec::new();
    let host = inspect.host_config.as_ref();
    let config = inspect.config.as_ref();

    if host.is_some_and(|h| h.privileged.unwrap_or(false)) {
        notes.push("--privileged".to_string());
    }
    if let Some(list) = host.and_then(|h| h.cap_add.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--cap-add ({})", list.len()));
    }
    if let Some(list) = host.and_then(|h| h.cap_drop.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--cap-drop ({})", list.len()));
    }
    if let Some(map) = host.and_then(|h| h.sysctls.as_ref())
        && !map.is_empty()
    {
        notes.push(format!("--sysctls ({})", map.len()));
    }
    if let Some(list) = host.and_then(|h| h.devices.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--device ({})", list.len()));
    }
    if let Some(map) = host.and_then(|h| h.tmpfs.as_ref())
        && !map.is_empty()
    {
        notes.push("--tmpfs".to_string());
    }
    let has_dns = host.is_some_and(|h| {
        h.dns.as_ref().is_some_and(|d| !d.is_empty())
            || h.dns_options.as_ref().is_some_and(|d| !d.is_empty())
            || h.dns_search.as_ref().is_some_and(|d| !d.is_empty())
    });
    if has_dns {
        notes.push("--dns".to_string());
    }
    if let Some(mode) = host.and_then(|h| h.pid_mode.as_deref())
        && !mode.is_empty()
    {
        notes.push("--pid".to_string());
    }
    // "" and "private" are the daemon's no-IPC-sharing defaults.
    if let Some(mode) = host.and_then(|h| h.ipc_mode.as_deref())
        && !matches!(mode, "" | "private")
    {
        notes.push("--ipc".to_string());
    }
    // "label=disable" is daemon-added (e.g. with --privileged on some hosts) —
    // not a user setting.
    if let Some(list) = host.and_then(|h| h.security_opt.as_ref())
        && list.iter().any(|opt| opt != "label=disable")
    {
        let real = list.iter().filter(|opt| *opt != "label=disable").count();
        notes.push(format!("--security-opt ({real})"));
    }
    if let Some(list) = host.and_then(|h| h.ulimits.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--ulimit ({})", list.len()));
    }
    // 64 MiB is the daemon's built-in /dev/shm default.
    if host.and_then(|h| h.shm_size).is_some_and(|s| s > 0 && s != 67_108_864) {
        notes.push("--shm-size".to_string());
    }
    if host.is_some_and(|h| h.auto_remove.unwrap_or(false)) {
        notes.push("--rm".to_string());
    }
    if let Some(list) = host.and_then(|h| h.group_add.as_ref())
        && !list.is_empty()
    {
        notes.push("--group-add".to_string());
    }
    if let Some(list) = host.and_then(|h| h.extra_hosts.as_ref())
        && !list.is_empty()
    {
        notes.push("--add-host".to_string());
    }
    if host.is_some_and(|h| h.readonly_rootfs.unwrap_or(false)) {
        notes.push("--read-only".to_string());
    }
    if host.and_then(|h| h.memory).is_some_and(|m| m > 0) {
        notes.push("--memory".to_string());
    }
    if host.and_then(|h| h.nano_cpus).is_some_and(|n| n > 0) {
        notes.push("--cpus".to_string());
    }
    // Custom network modes. No-ops: the daemon defaults, host (carried), and
    // compose's auto-created `{project}_default` bridge (replaced by the
    // managed network). Docker sometimes stores a raw network id instead of
    // a name — unrenderable noise, skipped.
    let compose_default = compose_project.map(|p| format!("{p}_default"));
    match host.and_then(|h| h.network_mode.as_deref()) {
        Some(mode)
            if !mode.is_empty()
                && !matches!(mode, "bridge" | "default" | "host")
                && compose_default.as_deref() != Some(mode)
                && !mode.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            notes.push(format!("--network {mode}"));
        }
        _ => {}
    }

    // Image-inherited config (USER, WORKDIR, HEALTHCHECK, STOPSIGNAL) applies
    // again on recreate — only flag values that override the image's own.
    if let Some(img) = image {
        if overrides_image(config.and_then(|c| c.user.as_deref()), img.user.as_deref()) {
            notes.push(format!("--user {}", config.and_then(|c| c.user.as_deref()).unwrap_or_default()));
        }
        if overrides_image(config.and_then(|c| c.working_dir.as_deref()), img.working_dir.as_deref()) {
            notes.push("-w".to_string());
        }
        if let Some(health) = config.and_then(|c| c.healthcheck.as_ref())
            && health.test.as_ref().is_some_and(|t| t.first().is_none_or(|first| first != "NONE"))
            && img.healthcheck.as_ref() != Some(health)
        {
            notes.push("--healthcheck".to_string());
        }
        if overrides_image(config.and_then(|c| c.stop_signal.as_deref()), img.stop_signal.as_deref()) {
            notes.push("--stop-signal".to_string());
        }
    }
    // Stop timeout is runtime-only (--stop-timeout): the image cannot set it.
    if config.and_then(|c| c.stop_timeout).is_some() {
        notes.push("--stop-timeout".to_string());
    }
    notes
}

/// A container-level setting that overrides the image's own value — docker
/// applies image defaults on recreate, so only genuine overrides are a loss.
/// Empty (and "/" for directories) counts as unset on both sides.
fn overrides_image(container: Option<&str>, image: Option<&str>) -> bool {
    fn norm(v: Option<&str>) -> &str {
        v.unwrap_or("").trim_end_matches('/')
    }
    let c = norm(container);
    !c.is_empty() && c != norm(image)
}

/// True when a container is managed by LiteBin (project workload, stack container,
/// `l8b-*` helper/updater/probe/transfer container, or `litebin.sidecar`).
fn is_litebin_managed_container(names: &[String], labels: Option<&HashMap<String, String>>) -> bool {
    let is_litebin_name = names.iter().any(|n| {
        let bare = n.trim_start_matches('/');
        bare.starts_with("litebin-") || bare.starts_with("l8b-")
    });
    let is_litebin_label =
        labels.is_some_and(|l| l.contains_key("litebin.project_id") || l.contains_key("litebin.sidecar"));
    is_litebin_name || is_litebin_label
}

/// The fixed shell script the scan helper runs inside the mounted dir. Built
/// from `COMPOSE_FILE_NAMES` so the checked names can never drift from the
/// direct-read path. The host dir only ever appears as the mount target
/// (`/l8b-src`) — the path itself never enters the script text.
fn compose_read_script() -> String {
    format!(
        "for f in {}; do if [ -f \"/l8b-src/$f\" ]; then printf \"{}\"; cat \"/l8b-src/$f\"; break; fi; done; \
         if [ -f /l8b-src/.env ]; then printf \"{}\"; cat /l8b-src/.env; fi",
        COMPOSE_FILE_NAMES.join(" "),
        COMPOSE_MARKER,
        ENV_MARKER,
    )
}

/// Split helper output at the markers back into `(compose_yaml, env_content)`.
/// Content is kept verbatim — `cat` emits the file bytes exactly. A missing
/// marker simply yields `None` for that file.
fn parse_helper_compose_output(output: &str) -> (Option<String>, Option<String>) {
    let Some((_, after_compose)) = output.split_once(COMPOSE_MARKER) else {
        // No compose marker: search the whole output for the env marker only.
        let env = output.split_once(ENV_MARKER).map(|(_, content)| content.to_string());
        return (None, env);
    };
    match after_compose.split_once(ENV_MARKER) {
        Some((compose_content, env_content)) => (Some(compose_content.to_string()), Some(env_content.to_string())),
        None => (Some(after_compose.to_string()), None),
    }
}

/// Keep only user-set values in the stored compose: image-inherited
/// LABEL/CMD/ENTRYPOINT re-applies from the image, and pinning it would
/// override newer images on recreate.
fn strip_image_inherited(
    cmd: Vec<String>,
    entrypoint: Vec<String>,
    labels: HashMap<String, String>,
    image: Option<&ImageConfig>,
) -> (Vec<String>, Vec<String>, BTreeMap<String, String>) {
    let Some(image) = image else {
        return (cmd, entrypoint, labels.into_iter().collect());
    };
    let cmd = if cmd == image.cmd.clone().unwrap_or_default() { Vec::new() } else { cmd };
    let entrypoint = if entrypoint == image.entrypoint.clone().unwrap_or_default() { Vec::new() } else { entrypoint };
    let mut labels = labels;
    if let Some(image_labels) = image.labels.as_ref() {
        labels.retain(|key, value| image_labels.get(key) != Some(value));
    }
    (cmd, entrypoint, labels.into_iter().collect())
}

/// Env a recreated service should carry: drop vars the image provides (it
/// re-applies them; a pinned copy would override newer images) and docker's
/// injected `HOSTNAME` (equals the runtime hostname — pinning it would embed
/// the old container id). User-added vars and overrides stay.
pub fn user_env_from_inspect(
    container_env: &[String],
    image_env: Option<&[String]>,
    runtime_hostname: Option<&str>,
) -> Vec<String> {
    container_env
        .iter()
        .filter(|kv| {
            let Some((key, value)) = kv.split_once('=') else { return true };
            if key == "HOSTNAME" && Some(value) == runtime_hostname {
                return false;
            }
            !image_env.is_some_and(|image| image.contains(kv))
        })
        .cloned()
        .collect()
}

/// Volumes are recorded by Docker volume NAME, not the daemon host path
/// (`source`) — the name is what adopted-volumes and re-scoping speak, and
/// the path couples the compose to the daemon's storage layout.
fn scanned_volume_from_mount(m: &bollard::models::MountPoint) -> Option<crate::scan::ScannedVolume> {
    let destination = m.destination.clone()?;
    let volume_type = match &m.typ {
        Some(MountPointTypeEnum::BIND) => "bind",
        Some(MountPointTypeEnum::VOLUME) => "volume",
        _ => "other",
    }
    .to_string();
    let source = if volume_type == "volume" {
        m.name.clone().filter(|name| !name.is_empty()).or_else(|| m.source.clone())?
    } else {
        m.source.clone()?
    };
    Some(crate::scan::ScannedVolume { source, destination, volume_type })
}

impl DockerManager {
    /// Rename a running container to a new name (zero-downtime, container keeps running).
    pub async fn rename_container(&self, container_id: &str, new_name: &str) -> anyhow::Result<()> {
        self.docker.rename_container(container_id, RenameContainerOptions { name: new_name.to_string() }).await?;
        tracing::info!(container_id = %container_id, new_name = %new_name, "renamed container");
        Ok(())
    }

    /// Scan all Docker containers on this host and return groups of foreign
    /// (non-LiteBin-managed) containers, ready to be imported.
    ///
    /// Containers are excluded if their name starts with `litebin-` or `l8b-`,
    /// or if they carry `litebin.project_id` / `litebin.sidecar` labels.
    /// Remaining containers are grouped by the `com.docker.compose.project` label;
    /// standalone containers (no label) each form their own single-container group.
    pub async fn scan_foreign_containers(&self) -> anyhow::Result<Vec<crate::scan::ScanGroup>> {
        use crate::scan::{ScanContainer, ScanGroup, ScannedPort, is_local_image, sanitize_project_id};
        use crate::types::DeployType;

        // List ALL containers (running + stopped)
        let all = self.docker.list_containers(Some(ListContainersOptions { all: true, ..Default::default() })).await?;

        // Collect container IDs that are not LiteBin-managed
        let foreign_ids: Vec<String> = all
            .into_iter()
            .filter(|c| !is_litebin_managed_container(c.names.as_deref().unwrap_or_default(), c.labels.as_ref()))
            .filter_map(|c| c.id)
            .collect();

        // Inspect each foreign container
        // Group by compose project key (or container name for standalone)
        let mut groups: HashMap<String, Vec<ScanContainer>> = HashMap::new();
        let mut group_meta: HashMap<String, (Option<String>, bool, bool, bool)> = HashMap::new();
        // group_meta: group_key → (compose_working_dir, compose_file_found, env_file_found, is_compose)
        // Image configs, fetched once per unique image: the conversion notes
        // flag image-config overrides, which needs the image's own values.
        let mut image_configs: HashMap<String, Option<ImageConfig>> = HashMap::new();

        for id in &foreign_ids {
            let inspect = match self.docker.inspect_container(id, None).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(container_id = %id, error = %e, "scan: failed to inspect container, skipping");
                    continue;
                }
            };

            let image = inspect.config.as_ref().and_then(|c| c.image.clone()).unwrap_or_default();
            let image_config = match image_configs.entry(image.clone()) {
                std::collections::hash_map::Entry::Occupied(o) => o.get().clone(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let fetched = if image.is_empty() {
                        None
                    } else {
                        self.docker.inspect_image(&image).await.ok().and_then(|i| i.config)
                    };
                    v.insert(fetched.clone());
                    fetched
                }
            };

            let raw_name = inspect.name.as_deref().unwrap_or("unknown").trim_start_matches('/').to_string();

            let labels = inspect.config.as_ref().and_then(|c| c.labels.as_ref()).cloned().unwrap_or_default();

            // Cmd/Entrypoint so a reconstructed compose (no compose file on
            // disk reachable from here) can reproduce the container's command.
            let cmd = inspect.config.as_ref().and_then(|c| c.cmd.clone()).unwrap_or_default();
            let entrypoint = inspect.config.as_ref().and_then(|c| c.entrypoint.clone()).unwrap_or_default();

            let state_str = inspect
                .state
                .as_ref()
                .and_then(|s| s.status.as_ref())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".to_string());

            let compose_project = labels.get("com.docker.compose.project").cloned();
            let service_name = labels.get("com.docker.compose.service").cloned().unwrap_or_else(|| "web".to_string());

            let group_key = compose_project.clone().unwrap_or_else(|| raw_name.clone());

            // Build ports from live network settings, filled from the configured
            // bindings — Docker drops network_settings.ports when a container is
            // stopped, but host_config.port_bindings persists, and imports of
            // stopped stacks must still see their published ports.
            let mut port_map: HashMap<(u16, String), ScannedPort> = HashMap::new();
            if let Some(ns_ports) = inspect.network_settings.as_ref().and_then(|ns| ns.ports.as_ref()) {
                for (spec, bindings) in ns_ports {
                    let parts: Vec<&str> = spec.splitn(2, '/').collect();
                    let Ok(internal) = parts[0].parse::<u16>() else { continue };
                    let protocol = parts.get(1).copied().unwrap_or("tcp").to_string();
                    let external = bindings
                        .as_ref()
                        .and_then(|b| b.first())
                        .and_then(|b| b.host_port.as_ref())
                        .and_then(|p| p.parse::<u16>().ok());
                    port_map.insert((internal, protocol.clone()), ScannedPort { internal, external, protocol });
                }
            }
            if let Some(bindings) = inspect.host_config.as_ref().and_then(|hc| hc.port_bindings.as_ref()) {
                for (spec, bound) in bindings {
                    let parts: Vec<&str> = spec.splitn(2, '/').collect();
                    let Ok(internal) = parts[0].parse::<u16>() else { continue };
                    let protocol = parts.get(1).copied().unwrap_or("tcp").to_string();
                    let key = (internal, protocol.clone());
                    let external = bound
                        .as_ref()
                        .and_then(|b| b.first())
                        .and_then(|b| b.host_port.as_ref())
                        .and_then(|p| p.parse::<u16>().ok());
                    match port_map.get_mut(&key) {
                        // Live binding wins; only fill the gaps (stopped containers).
                        Some(existing) if existing.external.is_none() => existing.external = external,
                        Some(_) => {}
                        None => {
                            port_map.insert(key, ScannedPort { internal, external, protocol });
                        }
                    }
                }
            }
            let mut ports: Vec<ScannedPort> = port_map.into_values().collect();
            ports.sort_by_key(|p| p.internal);

            // Build volumes from mounts
            let volumes: Vec<crate::scan::ScannedVolume> = inspect
                .mounts
                .as_ref()
                .map(|mounts| mounts.iter().filter_map(scanned_volume_from_mount).collect())
                .unwrap_or_default();

            let has_external_port = ports.iter().any(|p| p.external.is_some());

            // Detect locally-built images: a sha256 digest (definitely local), the
            // `com.docker.compose.dockerfile` label compose sets when `build:` was used,
            // or an image name matching the compose default "<project>-<service>".
            let has_build_label = labels.contains_key("com.docker.compose.dockerfile");
            let matches_build_pattern = compose_project.as_ref().is_some_and(|proj| {
                // docker-compose names built images as "<project>-<service>" or "<project>_<service>"
                let pat1 = format!("{}-{}", proj, service_name);
                let pat2 = format!("{}_{}", proj, service_name);
                let img_lower = image.to_lowercase();
                let name_part = img_lower.split(':').next().unwrap_or(&img_lower);
                name_part == pat1 || name_part == pat2
            });
            let image_is_local = is_local_image(&image) || has_build_label || matches_build_pattern;

            // Conditions that require stop + recreate (with consent) instead of
            // live adoption. Today: a bind mount exposing the Docker socket.
            let recreate_reasons = if volumes
                .iter()
                .any(|v| v.volume_type == "bind" && crate::docker::bind_source_exposes_docker_socket(&v.source))
            {
                vec![crate::scan::SOCKET_RECREATE_REASON.to_string()]
            } else {
                Vec::new()
            };

            // Only user-set values travel into the stored compose; `labels`
            // stays borrowed below for group_meta.
            let (cmd, entrypoint, scan_labels) =
                strip_image_inherited(cmd, entrypoint, labels.clone(), image_config.as_ref());

            groups.entry(group_key.clone()).or_default().push(ScanContainer {
                container_id: id.clone(),
                original_name: raw_name,
                service_name,
                image,
                state: state_str,
                ports,
                volumes,
                suggested_public: has_external_port, // refined below
                image_is_local,
                cmd,
                entrypoint,
                restart: restart_policy_from_inspect(&inspect),
                network_mode: network_mode_from_inspect(&inspect),
                labels: scan_labels,
                recreate_reasons,
                conversion_notes: uncaptured_settings_from_inspect(
                    &inspect,
                    image_config.as_ref(),
                    compose_project.as_deref(),
                ),
            });

            // Track group metadata (only needs to be set once per group)
            group_meta.entry(group_key.clone()).or_insert_with(|| {
                let working_dir = labels.get("com.docker.compose.project.working_dir").cloned();
                let (compose_found, env_found) = if let Some(ref dir) = working_dir {
                    let p = std::path::Path::new(dir);
                    let c = COMPOSE_FILE_NAMES.iter().any(|name| p.join(name).exists());
                    let e = p.join(".env").exists();
                    (c, e)
                } else {
                    (false, false)
                };
                let is_compose = compose_project.is_some();
                (working_dir, compose_found, env_found, is_compose)
            });
        }

        // Groups whose fs check missed the compose file: this process may be a
        // container that cannot see the recorded host dir. Read through a
        // transient bind-mount helper; failures keep the fs answer.
        let helper_targets: Vec<(String, String)> = group_meta
            .iter()
            .filter_map(|(key, (dir, found, _, _))| (!found).then(|| dir.clone().map(|d| (key.clone(), d))).flatten())
            .collect();
        let reads = futures_util::future::join_all(helper_targets.into_iter().map(|(key, dir)| async move {
            let result = self.read_host_compose_file(&dir).await;
            (key, result)
        }))
        .await;
        for (key, (compose, env)) in reads {
            if let Some(meta) = group_meta.get_mut(&key) {
                if compose.is_some() {
                    meta.1 = true;
                }
                if env.is_some() {
                    meta.2 = true;
                }
            }
        }

        // Build final ScanGroup list
        let mut scan_groups: Vec<ScanGroup> = groups
            .into_iter()
            .map(|(group_key, mut containers)| {
                let (compose_working_dir, compose_file_found, env_file_found, is_compose) =
                    group_meta.remove(&group_key).unwrap_or((None, false, false, false));

                // Refine suggested_public: only the container with the lowest external port
                // gets the flag set to true; clear it on all others.
                let best_idx = containers
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.ports.iter().any(|p| p.external.is_some()))
                    .min_by_key(|(_, c)| {
                        c.ports.iter().filter(|p| p.external.is_some()).map(|p| p.internal).min().unwrap_or(u16::MAX)
                    })
                    .map(|(idx, _)| idx);

                for (idx, c) in containers.iter_mut().enumerate() {
                    c.suggested_public = Some(idx) == best_idx;
                }

                let deploy_type = if is_compose { DeployType::Compose } else { DeployType::Image };

                let suggested_project_id = sanitize_project_id(&group_key);

                ScanGroup {
                    group_key,
                    suggested_project_id,
                    deploy_type,
                    compose_working_dir,
                    compose_file_found,
                    env_file_found,
                    containers,
                }
            })
            .collect();

        // Sort: compose groups first, then standalone; alphabetically within each
        scan_groups.sort_by(|a, b| {
            let a_compose = matches!(a.deploy_type, DeployType::Compose);
            let b_compose = matches!(b.deploy_type, DeployType::Compose);
            b_compose.cmp(&a_compose).then(a.group_key.cmp(&b.group_key))
        });

        Ok(scan_groups)
    }

    /// Read a compose group's original `compose.yaml` (+ `.env`) from the HOST
    /// filesystem via a one-shot helper container that bind-mounts the
    /// recorded directory read-only — the daemon resolves the host path even
    /// when this process (a container) cannot see it. Runs on this process's
    /// own image (`LITEBIN_SCAN_HELPER_IMAGE` overrides).
    ///
    /// Never errors: every failure returns `(None, None)` — the caller falls
    /// back to reconstruction. A directory deleted since the containers
    /// started is auto-created empty by the daemon and simply yields no files.
    pub async fn read_host_compose_file(&self, host_dir: &str) -> (Option<String>, Option<String>) {
        let host_dir = host_dir.trim();
        if host_dir.is_empty() {
            return (None, None);
        }
        let image = match std::env::var(SCAN_HELPER_IMAGE_ENV) {
            Ok(v) if !v.trim().is_empty() => v,
            _ => match self.self_image_name().await {
                Some(name) => name,
                None => {
                    // Not running inside a container (bare-metal/dev): the
                    // direct filesystem read already covers this case.
                    tracing::debug!("scan: helper image unavailable, host compose read skipped");
                    return (None, None);
                }
            },
        };
        let helper_name = format!("l8b-scan-compose-{:x}", rand::random::<u64>());
        let body = ContainerCreateBody {
            image: Some(image),
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            cmd: Some(vec![compose_read_script()]),
            labels: Some(HashMap::from([(SCAN_HELPER_LABEL.to_string(), "1".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(vec![format!("{host_dir}:/l8b-src:ro")]),
                network_mode: Some("none".to_string()),
                // Read-only job: drop everything, then just the read bits —
                // compose files may be owned by the invoking user.
                cap_drop: Some(vec!["ALL".to_string()]),
                cap_add: Some(vec!["DAC_OVERRIDE".to_string(), "DAC_READ_SEARCH".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(128 * 1024 * 1024),
                nano_cpus: Some(500_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = match self
            .docker
            .create_container(Some(CreateContainerOptions { name: Some(helper_name), platform: String::new() }), body)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(dir = %host_dir, error = %e, "scan: helper container create failed");
                return (None, None);
            }
        };
        let helper_id = created.id;
        const HELPER_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(15);
        let outcome: anyhow::Result<String> = async {
            self.docker.start_container(&helper_id, None::<StartContainerOptions>).await?;
            let deadline = tokio::time::Instant::now() + HELPER_TIMEOUT;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("helper timed out");
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let info = self.docker.inspect_container(&helper_id, None).await?;
                if !info.state.as_ref().and_then(|s| s.running).unwrap_or(false) {
                    break;
                }
            }
            let options = LogsOptions { stdout: true, stderr: true, tail: "all".to_string(), ..Default::default() };
            let mut stream = self.docker.logs(&helper_id, Some(options));
            let mut out = String::new();
            while let Some(item) = stream.next().await {
                if let Ok(log) = item {
                    out.push_str(&String::from_utf8_lossy(&log.into_bytes()));
                }
            }
            Ok(out)
        }
        .await;
        let _ = self
            .docker
            .remove_container(&helper_id, Some(RemoveContainerOptions { force: true, v: false, link: false }))
            .await;
        match outcome {
            Ok(output) => {
                let (compose, env) = parse_helper_compose_output(&output);
                if compose.is_none() {
                    tracing::debug!(dir = %host_dir, "scan: no compose file in helper output");
                }
                (compose, env)
            }
            Err(e) => {
                tracing::warn!(dir = %host_dir, error = %e, "scan: helper compose read failed");
                (None, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        DockerManager, compose_read_script, is_litebin_managed_container, network_mode_from_inspect,
        parse_helper_compose_output, restart_policy_from_inspect, scanned_volume_from_mount, strip_image_inherited,
        uncaptured_settings_from_inspect, user_env_from_inspect,
    };
    use crate::types::COMPOSE_FILE_NAMES;

    fn inspect_with(
        restart_name: Option<&str>,
        max_retries: Option<i64>,
        network_mode: &str,
    ) -> bollard::models::ContainerInspectResponse {
        let restart = restart_name
            .map(|n| serde_json::json!({"Name": n, "MaximumRetryCount": max_retries}))
            .unwrap_or(serde_json::Value::Null);
        let raw = serde_json::json!({"HostConfig": {"RestartPolicy": restart, "NetworkMode": network_mode}});
        serde_json::from_value(raw).unwrap()
    }

    #[test]
    fn restart_policy_maps_to_compose_form() {
        use bollard::models::ContainerInspectResponse;

        let inspect =
            |name: Option<&str>, n: Option<i64>| -> ContainerInspectResponse { inspect_with(name, n, "bridge") };
        assert_eq!(restart_policy_from_inspect(&inspect(Some("always"), None)).as_deref(), Some("always"));
        assert_eq!(
            restart_policy_from_inspect(&inspect(Some("unless-stopped"), None)).as_deref(),
            Some("unless-stopped")
        );
        assert_eq!(restart_policy_from_inspect(&inspect(Some("on-failure"), Some(3))).as_deref(), Some("on-failure:3"));
        // Absent/zero count = unlimited retries — plain `on-failure`.
        assert_eq!(restart_policy_from_inspect(&inspect(Some("on-failure"), None)).as_deref(), Some("on-failure"));
        assert_eq!(restart_policy_from_inspect(&inspect(Some("on-failure"), Some(0))).as_deref(), Some("on-failure"));
        // Docker's default — the engine forces `no` when compose is silent.
        assert_eq!(restart_policy_from_inspect(&inspect(Some("no"), None)), None);
        // No HostConfig at all.
        let bare: ContainerInspectResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(restart_policy_from_inspect(&bare), None);
    }

    #[test]
    fn network_mode_captures_host_only() {
        assert_eq!(network_mode_from_inspect(&inspect_with(None, None, "host")).as_deref(), Some("host"));
        assert_eq!(network_mode_from_inspect(&inspect_with(None, None, "bridge")), None);
        assert_eq!(network_mode_from_inspect(&inspect_with(None, None, "container:abc")), None);
        let bare: bollard::models::ContainerInspectResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(network_mode_from_inspect(&bare), None);
    }

    #[test]
    fn uncaptured_settings_list_what_the_reconstruction_drops() {
        let raw = serde_json::json!({
            "HostConfig": {
                "Privileged": true,
                "CapAdd": ["NET_ADMIN", "SYS_TIME"],
                "Sysctls": {"net.core.somaxconn": "1024"},
                "Devices": [{"PathOnHost": "/dev/tty", "PathInContainer": "/dev/tty", "CgroupPermissions": "rwm"}],
                "NetworkMode": "mynet",
                "AutoRemove": false
            },
            "Config": {
                "User": "1000:1000",
                "Healthcheck": {"Test": ["CMD-SHELL", "curl -f http://localhost/ || exit 1"]}
            }
        });
        let inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(raw).unwrap();
        // An image that declares none of these — user and healthcheck are
        // genuine overrides.
        let image: bollard::models::ImageConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(
            uncaptured_settings_from_inspect(&inspect, Some(&image), None),
            vec![
                "--privileged".to_string(),
                "--cap-add (2)".to_string(),
                "--sysctls (1)".to_string(),
                "--device (1)".to_string(),
                "--network mynet".to_string(),
                "--user 1000:1000".to_string(),
                "--healthcheck".to_string(),
            ]
        );
    }

    #[test]
    fn uncaptured_settings_skip_daemon_defaults() {
        // The daemon populates these for every container: Memory 0, NanoCpus 0,
        // ShmSize 64 MiB, IpcMode "private" — and adds "label=disable" to
        // SecurityOpt for privileged ones. None are user settings, and none
        // may earn notes on their own.
        let raw = serde_json::json!({
            "HostConfig": {
                "NetworkMode": "bridge",
                "Memory": 0,
                "NanoCpus": 0,
                "ShmSize": 67108864,
                "IpcMode": "private",
                "Privileged": true,
                "SecurityOpt": ["label=disable"]
            },
            "Config": {"WorkingDir": "/"}
        });
        let inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(raw).unwrap();
        // Image config unknown → image-inherited fields stay silent; the
        // daemon-added label=disable does not count as --security-opt.
        assert_eq!(uncaptured_settings_from_inspect(&inspect, None, None), vec!["--privileged".to_string()]);

        let bare: bollard::models::ContainerInspectResponse = serde_json::from_str("{}").unwrap();
        assert!(uncaptured_settings_from_inspect(&bare, None, None).is_empty());
    }

    #[test]
    fn uncaptured_settings_flag_overrides_not_image_defaults() {
        // The image declares USER/WORKDIR/HEALTHCHECK/STOPSIGNAL — docker
        // copies them into the container, and recreate applies them again
        // via the image. No notes for a container that matches its image.
        let image: bollard::models::ImageConfig = serde_json::from_value(serde_json::json!({
            "User": "postgres",
            "WorkingDir": "/var/lib/postgresql",
            "Healthcheck": {"Test": ["CMD", "pg_isready"]},
            "StopSignal": "SIGTERM"
        }))
        .unwrap();
        let inherited = serde_json::json!({
            "HostConfig": {"NetworkMode": "bridge"},
            "Config": {
                "User": "postgres",
                "WorkingDir": "/var/lib/postgresql",
                "Healthcheck": {"Test": ["CMD", "pg_isready"]},
                "StopSignal": "SIGTERM"
            }
        });
        let inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(inherited).unwrap();
        assert!(uncaptured_settings_from_inspect(&inspect, Some(&image), None).is_empty());

        // Genuine overrides flag.
        let overridden = serde_json::json!({
            "HostConfig": {"NetworkMode": "bridge"},
            "Config": {
                "User": "1000:1000",
                "WorkingDir": "/app",
                "Healthcheck": {"Test": ["CMD-SHELL", "true"]},
                "StopSignal": "SIGQUIT"
            }
        });
        let inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(overridden).unwrap();
        assert_eq!(
            uncaptured_settings_from_inspect(&inspect, Some(&image), None),
            vec![
                "--user 1000:1000".to_string(),
                "-w".to_string(),
                "--healthcheck".to_string(),
                "--stop-signal".to_string(),
            ]
        );
    }

    #[test]
    fn uncaptured_settings_note_container_network_mode() {
        let inspect = inspect_with(None, None, "container:abc");
        assert_eq!(uncaptured_settings_from_inspect(&inspect, None, None), vec!["--network container:abc".to_string()]);
        // host is carried — no note for it.
        let host = inspect_with(None, None, "host");
        assert!(uncaptured_settings_from_inspect(&host, None, None).is_empty());

        // Compose's auto-created default bridge — the managed network replaces
        // it; not a user setting.
        let compose_default = inspect_with(None, None, "demo-multi_default");
        assert!(uncaptured_settings_from_inspect(&compose_default, None, Some("demo-multi")).is_empty());
        // A compose-declared custom network is real topology — flagged.
        let compose_custom = inspect_with(None, None, "demo-multi_frontend");
        assert_eq!(
            uncaptured_settings_from_inspect(&compose_custom, None, Some("demo-multi")),
            vec!["--network demo-multi_frontend".to_string()]
        );
        // A raw network id is unrenderable noise — skipped.
        let raw_id = inspect_with(None, None, "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b");
        assert!(uncaptured_settings_from_inspect(&raw_id, None, Some("demo-multi")).is_empty());
    }

    #[test]
    fn excludes_litebin_and_l8b_helpers_and_sidecar_labels() {
        assert!(is_litebin_managed_container(&["/litebin-orchestrator".into()], None));
        assert!(is_litebin_managed_container(&["/l8b-updater-master".into()], None));
        assert!(is_litebin_managed_container(&["/l8b-updater-agent".into()], None));
        assert!(is_litebin_managed_container(&["/l8b-du-1a2b3c".into()], None));
        assert!(is_litebin_managed_container(&["/l8b-transfer-1a2b3c".into()], None));

        let sidecar = HashMap::from([("litebin.sidecar".to_string(), "1".to_string())]);
        assert!(is_litebin_managed_container(&["/custom-sidecar".into()], Some(&sidecar)));

        let project = HashMap::from([("litebin.project_id".to_string(), "myapp".to_string())]);
        assert!(is_litebin_managed_container(&["/custom-name".into()], Some(&project)));

        assert!(!is_litebin_managed_container(&["/postgres".into()], None));
        assert!(!is_litebin_managed_container(&["/zerobyte".into()], None));
    }

    #[test]
    fn compose_read_script_lists_every_known_compose_name() {
        let script = compose_read_script();
        for name in COMPOSE_FILE_NAMES {
            assert!(script.contains(name), "script must check {name}");
        }
        assert!(script.contains("/l8b-src/.env"));
        // The mount target is fixed; the host path never enters the script.
        assert!(!script.contains('\\'));
    }

    #[test]
    fn helper_output_parses_back_into_files() {
        // Compose only.
        let (compose, env) = parse_helper_compose_output("\n__L8B_COMPOSE__\nservices: {}\n");
        assert_eq!(compose.as_deref(), Some("services: {}\n"));
        assert_eq!(env, None);

        // Compose + env.
        let (compose, env) = parse_helper_compose_output("\n__L8B_COMPOSE__\nservices: {}\n\n__L8B_ENV__\nFOO=bar\n");
        assert_eq!(compose.as_deref(), Some("services: {}\n"));
        assert_eq!(env.as_deref(), Some("FOO=bar\n"));

        // Compose missing but .env present — env still travels to the
        // reconstruction arm of resolve_group_compose.
        let (compose, env) = parse_helper_compose_output("\n__L8B_ENV__\nFOO=bar\n");
        assert_eq!(compose, None);
        assert_eq!(env.as_deref(), Some("FOO=bar\n"));

        // Nothing found — the reconstruction fallback signal.
        let (compose, env) = parse_helper_compose_output("");
        assert_eq!(compose, None);
        assert_eq!(env, None);
    }

    /// Picks a helper image the local daemon already has — bare-metal tests
    /// cannot resolve a self image.
    async fn first_present_image(docker: &DockerManager, candidates: &[&str]) -> Option<String> {
        for candidate in candidates {
            if docker.docker.inspect_image(candidate).await.is_ok() {
                return Some((*candidate).to_string());
            }
        }
        None
    }

    // set_var is unsafe in edition 2024; this ignored test runs alone and no
    // other test reads the variable.
    #[allow(unsafe_code)]
    #[tokio::test]
    #[ignore = "requires a local Docker daemon"]
    async fn helper_reads_host_compose_files() {
        let manager = DockerManager::new("bridge".into(), 128 * 1024 * 1024, 0.25).unwrap();
        let Some(image) = first_present_image(&manager, &["busybox:1.36", "alpine:3.20"]).await else {
            eprintln!("skipping: no busybox/alpine image on the local daemon");
            return;
        };
        unsafe { std::env::set_var("LITEBIN_SCAN_HELPER_IMAGE", &image) };

        let dir = std::env::temp_dir().join(format!("l8b-scan-helper-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("compose.yaml"), "services:\n  web:\n    image: nginx:alpine\n").unwrap();
        std::fs::write(dir.join(".env"), "FOO=bar\n").unwrap();
        let dir_str = dir.to_string_lossy().trim_start_matches(r"\\?\").to_string();

        let (compose, env) = manager.read_host_compose_file(&dir_str).await;
        assert_eq!(compose.as_deref(), Some("services:\n  web:\n    image: nginx:alpine\n"));
        assert_eq!(env.as_deref(), Some("FOO=bar\n"));

        // A directory the daemon auto-creates empty yields no files.
        let missing = dir.parent().unwrap().join("l8b-scan-helper-missing-dir");
        let (compose, env) = manager.read_host_compose_file(&missing.to_string_lossy()).await;
        assert_eq!(compose, None);
        assert_eq!(env, None);

        std::fs::remove_dir_all(&dir).ok();
    }

    fn image_config(json: serde_json::Value) -> bollard::models::ImageConfig {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn strip_image_inherited_keeps_user_values_only() {
        // Nothing user-set: cmd/entrypoint/labels equal to the image's own.
        let image = image_config(serde_json::json!({
            "Cmd": ["nginx", "-g", "daemon off;"],
            "Entrypoint": ["/docker-entrypoint.sh"],
            "Labels": {"maintainer": "nginx"},
        }));
        let (cmd, entrypoint, labels) = strip_image_inherited(
            vec!["nginx".into(), "-g".into(), "daemon off;".into()],
            vec!["/docker-entrypoint.sh".into()],
            HashMap::from([("maintainer".to_string(), "nginx".to_string())]),
            Some(&image),
        );
        assert_eq!((cmd.as_slice(), entrypoint.as_slice()), (&[] as &[String], &[] as &[String]));
        assert!(labels.is_empty());

        // Overrides and additions survive.
        let (cmd, entrypoint, labels) = strip_image_inherited(
            vec!["sh".into()],
            vec!["/custom-init.sh".into()],
            HashMap::from([("maintainer".to_string(), "me".to_string()), ("app.mode".to_string(), "live".to_string())]),
            Some(&image),
        );
        assert_eq!(cmd, vec!["sh".to_string()]);
        assert_eq!(entrypoint, vec!["/custom-init.sh".to_string()]);
        assert_eq!(labels["maintainer"], "me");
        assert_eq!(labels["app.mode"], "live");

        // No image config (inspect failed): keep everything, unchanged.
        let (cmd, entrypoint, labels) =
            strip_image_inherited(vec!["sh".into()], vec![], HashMap::from([("a".to_string(), "b".to_string())]), None);
        assert_eq!(cmd, vec!["sh".to_string()]);
        assert_eq!(entrypoint, Vec::<String>::new());
        assert_eq!(labels["a"], "b");
    }

    #[test]
    fn user_env_from_inspect_filters_image_and_hostname() {
        let image_env = vec!["PATH=/usr/bin".to_string(), "NGINX_VERSION=1.31".to_string()];
        let env = user_env_from_inspect(
            &[
                // image-provided: dropped.
                "PATH=/usr/bin".to_string(),
                "NGINX_VERSION=1.31".to_string(),
                // user override of an image var (newer value): kept.
                "NGINX_VERSION=1.32".to_string(),
                // user-added: kept.
                "MY_FLAG=1".to_string(),
                // docker-injected hostname: dropped.
                "HOSTNAME=deadbeef01".to_string(),
                // user-set hostname (differs from the runtime one): kept.
                "HOSTNAME=web1".to_string(),
            ],
            Some(&image_env),
            Some("deadbeef01"),
        );
        assert_eq!(env, vec!["NGINX_VERSION=1.32".to_string(), "MY_FLAG=1".to_string(), "HOSTNAME=web1".to_string()]);

        // No image env available: everything but the injected HOSTNAME stays.
        let env =
            user_env_from_inspect(&["FOO=1".to_string(), "HOSTNAME=deadbeef01".to_string()], None, Some("deadbeef01"));
        assert_eq!(env, vec!["FOO=1".to_string()]);
    }

    fn mount(json: serde_json::Value) -> bollard::models::MountPoint {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn volume_mounts_record_the_docker_volume_name() {
        // Named volume: the name, not the daemon host path Docker reports as source.
        let vol = mount(serde_json::json!({
            "Type": "volume",
            "Name": "demo-flags-data",
            "Source": "/var/lib/docker/volumes/demo-flags-data/_data",
            "Destination": "/usr/share/nginx/html",
        }));
        let v = scanned_volume_from_mount(&vol).expect("volume mount mapped");
        assert_eq!(v.source, "demo-flags-data");
        assert_eq!(v.volume_type, "volume");

        // Bind: the absolute host path stays.
        let bind = mount(serde_json::json!({
            "Type": "bind",
            "Source": "/srv/site",
            "Destination": "/usr/share/nginx/html",
        }));
        let v = scanned_volume_from_mount(&bind).expect("bind mount mapped");
        assert_eq!(v.source, "/srv/site");
        assert_eq!(v.volume_type, "bind");

        // A volume mount without a name falls back to the source path.
        let unnamed = mount(serde_json::json!({
            "Type": "volume",
            "Source": "/var/lib/docker/volumes/abc123/_data",
            "Destination": "/data",
        }));
        let v = scanned_volume_from_mount(&unnamed).expect("unnamed volume mapped");
        assert_eq!(v.source, "/var/lib/docker/volumes/abc123/_data");

        // Mounts without a destination are skipped.
        assert!(scanned_volume_from_mount(&mount(serde_json::json!({"Type": "bind"}))).is_none());
    }
}
