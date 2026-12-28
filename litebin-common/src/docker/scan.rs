use std::collections::{BTreeMap, HashMap};

use bollard::models::{ContainerInspectResponse, MountPointTypeEnum, RestartPolicyNameEnum};
use bollard::query_parameters::{ListContainersOptions, RenameContainerOptions};

use crate::types::COMPOSE_FILE_NAMES;

use super::DockerManager;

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

/// `docker run` settings the reconstructed compose does not carry — the
/// import review lists them so the user knows they recreate with LiteBin's
/// defaults. Deliberately excludes what LiteBin overrides for every service
/// anyway (pids limit, log rotation, capability policy): the preview's
/// project-level Overridden finding already declares those.
fn uncaptured_settings_from_inspect(inspect: &ContainerInspectResponse) -> Vec<String> {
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
    if let Some(mode) = host.and_then(|h| h.ipc_mode.as_deref())
        && !mode.is_empty()
    {
        notes.push("--ipc".to_string());
    }
    if let Some(list) = host.and_then(|h| h.security_opt.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--security-opt ({})", list.len()));
    }
    if let Some(list) = host.and_then(|h| h.ulimits.as_ref())
        && !list.is_empty()
    {
        notes.push(format!("--ulimit ({})", list.len()));
    }
    if host.and_then(|h| h.shm_size).is_some() {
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
    if host.and_then(|h| h.memory).is_some() {
        notes.push("--memory".to_string());
    }
    if host.and_then(|h| h.nano_cpus).is_some() {
        notes.push("--cpus".to_string());
    }
    // Custom network modes (host is carried; bridge/default are no-ops).
    match host.and_then(|h| h.network_mode.as_deref()) {
        Some(mode) if !mode.is_empty() && !matches!(mode, "bridge" | "default" | "host") => {
            notes.push(format!("--network {mode}"));
        }
        _ => {}
    }

    if let Some(user) = config.and_then(|c| c.user.as_deref())
        && !user.is_empty()
    {
        notes.push(format!("--user {user}"));
    }
    if let Some(dir) = config.and_then(|c| c.working_dir.as_deref())
        && !dir.is_empty()
    {
        notes.push("-w".to_string());
    }
    // A declared healthcheck (["NONE"] means the image's is disabled) is not
    // carried into the stored compose.
    if let Some(health) = config.and_then(|c| c.healthcheck.as_ref())
        && health.test.as_ref().is_some_and(|t| t.first().is_none_or(|first| first != "NONE"))
    {
        notes.push("--healthcheck".to_string());
    }
    if let Some(signal) = config.and_then(|c| c.stop_signal.as_deref())
        && !signal.is_empty()
    {
        notes.push("--stop-signal".to_string());
    }
    if config.and_then(|c| c.stop_timeout).is_some() {
        notes.push("--stop-timeout".to_string());
    }
    notes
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
        use crate::scan::{ScanContainer, ScanGroup, ScannedPort, ScannedVolume, is_local_image, sanitize_project_id};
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

        for id in &foreign_ids {
            let inspect = match self.docker.inspect_container(id, None).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(container_id = %id, error = %e, "scan: failed to inspect container, skipping");
                    continue;
                }
            };

            let raw_name = inspect.name.as_deref().unwrap_or("unknown").trim_start_matches('/').to_string();

            let labels = inspect.config.as_ref().and_then(|c| c.labels.as_ref()).cloned().unwrap_or_default();

            let image = inspect.config.as_ref().and_then(|c| c.image.clone()).unwrap_or_default();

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
            let volumes: Vec<ScannedVolume> = inspect
                .mounts
                .as_ref()
                .map(|mounts| {
                    mounts
                        .iter()
                        .filter_map(|m| {
                            let source = m.source.clone()?;
                            let destination = m.destination.clone()?;
                            let volume_type = match &m.typ {
                                Some(MountPointTypeEnum::BIND) => "bind",
                                Some(MountPointTypeEnum::VOLUME) => "volume",
                                _ => "other",
                            }
                            .to_string();
                            Some(ScannedVolume { source, destination, volume_type })
                        })
                        .collect()
                })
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

            // Labels are carried verbatim; the compose emission filters the
            // reserved prefixes. `labels` stays borrowed below for group_meta.
            let scan_labels: BTreeMap<String, String> = labels.clone().into_iter().collect();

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
                best_effort: uncaptured_settings_from_inspect(&inspect),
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
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        is_litebin_managed_container, network_mode_from_inspect, restart_policy_from_inspect,
        uncaptured_settings_from_inspect,
    };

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
        assert_eq!(
            uncaptured_settings_from_inspect(&inspect),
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
    fn uncaptured_settings_skip_defaults_and_overridden_policy() {
        // Default bridge networking, no healthcheck, an image-disabled
        // healthcheck ("NONE"), and an unset AutoRemove produce no notes —
        // pids/log/capability policy is the preview's Overridden finding.
        let raw = serde_json::json!({
            "HostConfig": {"NetworkMode": "bridge"},
            "Config": {"Healthcheck": {"Test": ["NONE"]}}
        });
        let inspect: bollard::models::ContainerInspectResponse = serde_json::from_value(raw).unwrap();
        assert!(uncaptured_settings_from_inspect(&inspect).is_empty());

        let bare: bollard::models::ContainerInspectResponse = serde_json::from_str("{}").unwrap();
        assert!(uncaptured_settings_from_inspect(&bare).is_empty());
    }

    #[test]
    fn uncaptured_settings_note_container_network_mode() {
        let inspect = inspect_with(None, None, "container:abc");
        assert_eq!(uncaptured_settings_from_inspect(&inspect), vec!["--network container:abc".to_string()]);
        // host is carried — no note for it.
        let host = inspect_with(None, None, "host");
        assert!(uncaptured_settings_from_inspect(&host).is_empty());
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
}
