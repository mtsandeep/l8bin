use std::collections::HashMap;

use bollard::models::{ContainerCreateBody, HealthConfig, HostConfig};
use compose_bollard::{BollardMappingOptions, ComposeFile, ComposeParser};

use crate::types::{NetworkConfig, RunServiceConfig, is_windows_drive_path};

/// Parse a single compose port spec into its **container** port.
/// Handles short (`3000`), host-remapped (`8080:3000`), IP-bound
/// (`127.0.0.1:8080:3000`), and protocol-suffixed (`3000/udp`) forms.
/// (Same logic the first-port extraction used inline — now shared.)
pub fn container_port(spec: &str) -> Option<u16> {
    let core = spec.rsplit_once('/').map(|(c, _)| c).unwrap_or(spec);
    core.split(':').next_back()?.parse().ok()
}

/// All container ports a service exposes, deduped and sorted.
/// Replaces the old `.ports.first()` extraction that only kept the first port.
pub fn service_container_ports(ports: &Option<Vec<String>>) -> Vec<u16> {
    let mut out: Vec<u16> = ports.iter().flatten().filter_map(|spec| container_port(spec)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Result of building service configs from a compose file.
/// Contains everything needed to deploy/wake a multi-service project.
pub struct ComposeRunPlan {
    /// Service names in topological (dependency) order (flattened).
    pub service_order: Vec<String>,
    /// Service names grouped by topological level for parallel startup.
    /// Services within the same level have no dependencies on each other.
    pub service_levels: Vec<Vec<String>>,
    /// service_name → [(dep_name, condition)] from depends_on.
    /// Conditions: "service_started" (default), "service_healthy", "service_completed_successfully".
    pub dependency_conditions: HashMap<String, Vec<(String, String)>>,
    /// Name of the public-facing service (if any).
    pub pub_service_name: Option<String>,
    /// Per-service RunServiceConfig, aligned with service_order.
    pub configs: Vec<RunServiceConfig>,
}

impl ComposeRunPlan {
    /// Service names that declared a Docker socket in their stored run plan.
    /// This is intentionally based on declarations, not workload image names.
    pub fn docker_socket_requester_names(&self) -> std::collections::HashSet<String> {
        self.configs
            .iter()
            .filter(|config| config_requests_docker_socket(config))
            .map(|config| config.service_name.clone())
            .collect()
    }

    /// Names of host-network workloads whose immutable environment points at
    /// the managed observation proxy's ephemeral loopback port.
    pub fn host_docker_observer_names(&self) -> std::collections::HashSet<String> {
        self.configs
            .iter()
            .filter(|config| config.host_network && config.docker_observe)
            .map(|config| config.service_name.clone())
            .collect()
    }

    /// Exclude the proxy from this operation while retaining the observation
    /// settings already injected into workload configs.
    pub fn reuse_existing_docker_observe_proxy(&mut self) {
        self.service_order.retain(|name| name != crate::types::DOCKER_PROXY_SERVICE);
        for level in &mut self.service_levels {
            level.retain(|name| name != crate::types::DOCKER_PROXY_SERVICE);
        }
        self.service_levels.retain(|level| !level.is_empty());
        self.configs.retain(|config| !config.is_managed_docker_proxy);
    }

    /// Build a `ComposeRunPlan` from a pre-parsed `ComposeFile`.
    /// Use this when you've already parsed/validated the compose (e.g. deploy path).
    /// `strict` (real container start) also enforces compose `env_file`:
    /// a missing required file fails the plan; lenient parses skip it.
    pub fn from_compose(
        compose: &ComposeFile,
        project_id: &str,
        extra_env: &[String],
        instance_id: Option<&str>,
        strict: bool,
    ) -> anyhow::Result<Self> {
        if compose.services.contains_key(crate::types::DOCKER_PROXY_SERVICE) {
            anyhow::bail!(
                "service name '{}' is reserved for LiteBin's managed Docker observation proxy",
                crate::types::DOCKER_PROXY_SERVICE
            );
        }
        let service_levels = compose.topological_levels().map_err(|e| anyhow::anyhow!("dependency error: {}", e))?;

        let service_order: Vec<String> = service_levels.iter().flatten().cloned().collect();

        let pub_service_name =
            compose.detect_public_service().map_err(|e| anyhow::anyhow!("public service detection: {}", e))?;

        // Build dependency_conditions map from all services
        let mut dependency_conditions: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (name, service) in &compose.services {
            let conditions = service.dependency_conditions();
            if !conditions.is_empty() {
                dependency_conditions.insert(name.clone(), conditions);
            }
        }

        let oneshot_names = compose.oneshot_service_names();
        let configs = build_configs(
            compose,
            project_id,
            extra_env,
            instance_id,
            &pub_service_name,
            &service_order,
            &oneshot_names,
            strict,
        )?;

        Ok(Self { service_order, service_levels, dependency_conditions, pub_service_name, configs })
    }

    /// Check if a service's healthcheck should be waited for.
    /// Returns true if any service in a later level depends on this service
    /// with condition "service_healthy".
    pub fn needs_healthy_wait(&self, svc_name: &str) -> bool {
        for conditions in self.dependency_conditions.values() {
            for (dep, cond) in conditions {
                if dep == svc_name && cond == "service_healthy" {
                    return true;
                }
            }
        }
        false
    }

    /// Check if dependents wait for this service to exit successfully.
    pub fn needs_completed_wait(&self, svc_name: &str) -> bool {
        for conditions in self.dependency_conditions.values() {
            for (dep, cond) in conditions {
                if dep == svc_name && cond == "service_completed_successfully" {
                    return true;
                }
            }
        }
        false
    }

    /// Replace Docker socket declarations with access to a read-only observation proxy.
    /// Only services that declared a Docker socket receive `DOCKER_HOST`.
    pub fn inject_docker_observe_proxy(&mut self, project_id: &str) -> anyhow::Result<bool> {
        let proxy_name = crate::types::DOCKER_PROXY_SERVICE.to_string();
        if !self.configs.iter().any(config_requests_docker_socket) {
            return Ok(false);
        }
        let config_dir = crate::types::projects_dir().join(project_id).join("docker-observe");
        std::fs::create_dir_all(&config_dir)?;
        let proxy_config_path = config_dir.join("haproxy.cfg");
        std::fs::write(&proxy_config_path, crate::types::DOCKER_OBSERVE_HAPROXY_CONFIG)?;
        let instance_id = self.configs.first().and_then(|config| config.instance_id.clone());
        let project_network = crate::types::project_network_name(project_id, instance_id.as_deref());
        let observe_network = crate::types::docker_observe_network_name(project_id, instance_id.as_deref());

        for config in &mut self.configs {
            if config_requests_docker_socket(config) {
                config.docker_observe = true;
                config.env.retain(|value| !value.starts_with("DOCKER_HOST="));
                if !config.host_network {
                    config.env.push(format!("DOCKER_HOST=tcp://{}:2375", proxy_name));
                    config.networks = Some(vec![
                        NetworkConfig {
                            name: project_network.clone(),
                            aliases: Some(vec![config.service_name.clone()]),
                        },
                        NetworkConfig { name: observe_network.clone(), aliases: None },
                    ]);
                }
            }
        }
        let host_requester = self.configs.iter().any(|config| config.host_network && config.docker_observe);

        // Build a minimal bollard config to trigger the compose path in
        // run_service_container(), which connects to the per-project network.
        let create_body = ContainerCreateBody {
            image: Some(crate::types::DOCKER_OBSERVE_PROXY_IMAGE.to_string()),
            user: Some("0:0".to_string()),
            healthcheck: Some(HealthConfig {
                test: Some(vec![
                    "CMD".into(),
                    "wget".into(),
                    "-q".into(),
                    "-O".into(),
                    "-".into(),
                    "http://127.0.0.1:2375/_ping".into(),
                ]),
                interval: Some(1_000_000_000),
                timeout: Some(1_000_000_000),
                retries: Some(15),
                start_period: Some(2_000_000_000),
                ..Default::default()
            }),
            labels: Some(std::collections::HashMap::from([
                ("com.docker.compose.project".into(), project_id.into()),
                ("com.docker.compose.service".into(), crate::types::DOCKER_PROXY_SERVICE.into()),
            ])),
            ..Default::default()
        };
        let host_config = HostConfig { ..Default::default() };

        let proxy_config = RunServiceConfig {
            project_id: project_id.to_string(),
            service_name: proxy_name.clone(),
            label_group: None,
            instance_id,
            image: crate::types::DOCKER_OBSERVE_PROXY_IMAGE.to_string(),
            port: None,
            cmd: None,
            entrypoint: None,
            working_dir: None,
            user: None,
            env: vec![],
            memory_limit_mb: None,
            cpu_limit: None,
            shm_size: None,
            tmpfs: None,
            read_only: None,
            extra_hosts: None,
            networks: Some(vec![NetworkConfig { name: observe_network, aliases: Some(vec![proxy_name.clone()]) }]),
            host_network: false,
            binds: Some(vec![
                "/var/run/docker.sock:/var/run/docker.sock".to_string(),
                format!("projects/{project_id}/docker-observe/haproxy.cfg:/usr/local/etc/haproxy/haproxy.cfg:ro"),
            ]),
            is_public: false,
            is_oneshot: false,
            bollard_create_body: Some(create_body),
            bollard_host_config: Some(host_config),
            allow_raw_ports: false,
            raw_port_host_overrides: HashMap::new(),
            docker_observe: true,
            is_managed_docker_proxy: true,
        };
        let mut proxy_config = proxy_config;
        // This is an internal-only loopback publication used solely by host-network
        // requesters. It is never a project public port.
        if host_requester {
            proxy_config.port = Some(2375);
        }

        // Insert at the beginning of service_order and into its own topological
        // level (level 0) so the proxy starts and becomes network-ready before
        // any real services that might need docker.sock.
        self.service_order.insert(0, proxy_name.clone());
        self.service_levels.insert(0, vec![proxy_name.clone()]);
        self.configs.insert(0, proxy_config);
        Ok(true)
    }

    /// Inject the exact loopback endpoint assigned to the managed proxy into
    /// host-network Docker observation requesters.
    pub fn inject_host_docker_proxy_endpoint(&mut self, mapped_port: u16) {
        for config in &mut self.configs {
            if config.host_network && config.docker_observe {
                config.env.retain(|value| !value.starts_with("DOCKER_HOST="));
                config.env.push(format!("DOCKER_HOST=tcp://127.0.0.1:{mapped_port}"));
            }
        }
    }

    /// Expand a partial replacement so a new ephemeral proxy endpoint is
    /// installed atomically with every host-network requester that embeds it.
    pub fn expand_for_docker_proxy_replacement(&self, targets: &mut std::collections::HashSet<String>) {
        targets.insert(crate::types::DOCKER_PROXY_SERVICE.to_string());
        targets.extend(self.host_docker_observer_names());
    }

    /// Build a minimal `ComposeRunPlan` for a single-service project.
    /// Used when no compose.yaml exists (single-service projects use
    /// `RunServiceConfig::from_project()` to build the config).
    pub fn single_service(config: RunServiceConfig) -> Self {
        let name = config.service_name.clone();
        Self {
            service_order: vec![name.clone()],
            service_levels: vec![vec![name.clone()]],
            dependency_conditions: HashMap::new(),
            pub_service_name: Some(name),
            configs: vec![config],
        }
    }
}

/// Build a `ComposeRunPlan` from compose YAML string.
/// Parses with variable interpolation, validates, and builds configs in one step.
/// Use this when you just need the plan (e.g. agent wake, batch-run).
///
/// `strict` controls `${VAR:?msg}`: pass `true` at runtime (node `.env` available),
/// `false` for central validation/analysis that has no runtime secrets.
pub fn build_compose_run_plan(
    compose_yaml: &str,
    project_id: &str,
    extra_env: &[String],
    instance_id: Option<&str>,
    strict: bool,
) -> anyhow::Result<ComposeRunPlan> {
    let compose = ComposeParser::parse_with_interpolation(compose_yaml, extra_env, strict)
        .map_err(|e| anyhow::anyhow!("invalid compose: {}", e))?;

    ComposeRunPlan::from_compose(&compose, project_id, extra_env, instance_id, strict)
}

#[allow(clippy::too_many_arguments)]
fn build_configs(
    compose: &ComposeFile,
    project_id: &str,
    extra_env: &[String],
    instance_id: Option<&str>,
    pub_service_name: &Option<String>,
    service_order: &[String],
    oneshot_names: &std::collections::HashSet<String>,
    strict: bool,
) -> anyhow::Result<Vec<RunServiceConfig>> {
    let env_map: HashMap<String, String> = extra_env
        .iter()
        .filter_map(|s| {
            let mut parts = s.splitn(2, '=');
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect();

    let options = BollardMappingOptions { env_overrides: env_map, auto_tmpfs_for_readonly: true };

    // The compose file lives at projects/<id>/compose.yaml on this node.
    let env_file_base = crate::types::projects_dir().join(project_id);

    // Volumes adopted at import (x-litebin.adopted-volumes) mount verbatim —
    // never scoped — so the adopted data keeps being mounted across recreates.
    let adopted_volumes = compose.adopted_volume_names().clone();

    let mut configs = Vec::new();
    for svc_name in service_order {
        let Some(svc) = compose.services.get(svc_name) else { continue };
        let Some(image) = svc.image.clone() else { continue };

        let is_public = pub_service_name.as_deref() == Some(svc_name.as_str());
        let is_oneshot = oneshot_names.contains(svc_name);

        let port: Option<u16> = svc.ports.as_ref().and_then(|p| p.first()).and_then(|p| container_port(p));

        let bollard_config = svc.to_bollard_config(&options);

        // Preserve explicit compose host-port remaps for the raw-ports binder.
        let raw_port_host_overrides: HashMap<String, u16> = svc
            .port_specs()
            .into_iter()
            .filter_map(|(cport, proto, hport)| hport.map(|h| (format!("{}/{}", cport, proto), h)))
            .collect();

        let memory_limit_mb: Option<i64> = svc.memory_bytes().map(|bytes| (bytes / (1024 * 1024)) as i64);
        let cpu_limit: Option<f64> =
            svc.cpus.as_ref().and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())));

        // Scope named volumes to the project (e.g. "pgdata" -> "myproject_pgdata").
        // Only prefix volumes whose source doesn't start with / or ./ (those are
        // host bind mounts, not Docker named volumes); adopted volumes stay
        // verbatim (see `adopted_volumes` above).
        let binds = svc.volumes.as_ref().map(|vols| {
            vols.iter()
                .map(|v| match volume_spec_source(v) {
                    Some(source) if adopted_volumes.contains(source) => v.clone(),
                    _ => scope_volume_name(v, project_id),
                })
                .collect::<Vec<_>>()
        });

        // env_file value-interpolation pool, compose-go order: runtime env >
        // compose `environment:` values, with env-file keys joining after both.
        let mut env_file_interp_env: HashMap<String, String> = svc
            .env_list()
            .iter()
            .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        for kv in extra_env {
            if let Some((k, v)) = kv.split_once('=') {
                env_file_interp_env.insert(k.to_string(), v.to_string());
            }
        }

        // env_file values append AFTER the runtime env so they win for duplicate
        // keys (the container create merge is last-entry-wins).
        let env_file_env = crate::compose_env_file::resolve_service_env_files(
            &env_file_base,
            &svc.env_file_specs(),
            &env_file_interp_env,
            strict,
        )
        .map_err(|e| anyhow::anyhow!("service '{svc_name}': {e}"))?;
        // Env order = ascending priority, appended after the compose
        // environment in the create body — last-entry-wins yields docker
        // precedence: environment: > env_file > runtime env. Bare `KEY`
        // entries inherit from the runtime env; dropped when unset.
        let mut env = extra_env.to_vec();
        env.extend(env_file_env);
        for entry in svc.env_list() {
            if entry.contains('=') {
                env.push(entry);
            } else if let Some(kv) = extra_env.iter().find(|kv| kv.split_once('=').is_some_and(|(k, _)| *k == entry)) {
                env.push(kv.clone());
            }
        }

        configs.push(RunServiceConfig {
            project_id: project_id.to_string(),
            service_name: svc_name.clone(),
            label_group: None,
            instance_id: instance_id.map(|s| s.to_string()),
            image,
            port,
            cmd: None,
            entrypoint: None,
            working_dir: svc.working_dir.clone(),
            user: svc.user.clone(),
            env,
            memory_limit_mb,
            cpu_limit,
            shm_size: None,
            tmpfs: None,
            read_only: None,
            extra_hosts: None,
            networks: None,
            host_network: svc.uses_host_network(),
            binds,
            is_public,
            is_oneshot,
            bollard_create_body: Some(bollard_config.create_body),
            bollard_host_config: Some(bollard_config.host_config),
            allow_raw_ports: false,
            raw_port_host_overrides,
            docker_observe: false,
            is_managed_docker_proxy: false,
        });
    }
    Ok(configs)
}

fn config_requests_docker_socket(config: &RunServiceConfig) -> bool {
    config.binds.as_ref().is_some_and(|binds| {
        binds.iter().any(|bind| bind.split(':').next().is_some_and(crate::docker::is_docker_socket_source))
    })
}

/// Scope volume names in a compose volume spec with the project ID.
///
/// - `pgdata:/var/lib/postgresql/data` -> `litebin_myproject_pgdata:/var/lib/postgresql/data`
/// - `/host/path:/container/path` -> unchanged (absolute bind mount)
/// - `./data:/container/path` -> `projects/myproject/data:/container/path` (bind mount under project dir)
/// - `D:/host/path:/container/path` -> `/d/host/path:/container/path` (Windows path
///   converted to MSYS-style so the colon doesn't conflict with Docker's bind separator)
fn scope_volume_name(volume_spec: &str, project_id: &str) -> String {
    // Windows drive-letter paths like "D:/foo:/bar" — the first colon is the drive
    // separator, not the mount separator.  Convert to /d/... format to avoid
    // colon conflicts in Docker's bind mount parser.
    let (source, rest) = if is_windows_drive_path(volume_spec) {
        // Convert "D:/foo" to "/d/foo" (MSYS-style) to eliminate the drive colon
        let drive = volume_spec.as_bytes()[0];
        let sep = if volume_spec.as_bytes()[2] == b'\\' { '/' } else { volume_spec.as_bytes()[2] as char };
        let converted = format!("/{}{}{}", drive as char, sep, &volume_spec[3..]);
        // Find the mount separator in the converted path
        match converted.split_once(':') {
            Some((src, rest)) => (src.to_string(), rest.to_string()),
            None => return converted,
        }
    } else {
        match volume_spec.split_once(':') {
            Some((src, rest)) => (src.to_string(), rest.to_string()),
            None => return volume_spec.to_string(),
        }
    };

    format!("{}:{}", crate::types::scope_volume_source(&source, project_id), rest)
}

/// The source side of a compose volume spec ("pgdata" out of
/// "pgdata:/var/lib/postgresql/data"). Adopted volumes are always simple
/// named Docker volumes — Windows-path and other bind specs simply never
/// match the adopted set, so plain colon splitting is enough here.
fn volume_spec_source(volume_spec: &str) -> Option<&str> {
    volume_spec.split_once(':').map(|(src, _)| src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_observe_is_injected_only_into_socket_requesters() {
        let project_id = format!(
            "observe-test-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let yaml = r#"
services:
  observer:
    image: example/observer
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
  app:
    image: example/app
"#;
        let mut plan = build_compose_run_plan(yaml, &project_id, &[], None, false).unwrap();
        plan.inject_docker_observe_proxy(&project_id).unwrap();

        let observer = plan.configs.iter().find(|c| c.service_name == "observer").unwrap();
        let app = plan.configs.iter().find(|c| c.service_name == "app").unwrap();
        let proxy = plan.configs.iter().find(|c| c.service_name == crate::types::DOCKER_PROXY_SERVICE).unwrap();

        assert!(
            observer
                .env
                .iter()
                .any(|v| { v == &format!("DOCKER_HOST=tcp://{}:2375", crate::types::DOCKER_PROXY_SERVICE) })
        );
        assert!(!app.env.iter().any(|v| v.starts_with("DOCKER_HOST=")));
        let observe_network = crate::types::docker_observe_network_name(&project_id, None);
        assert!(observer.networks.as_ref().unwrap().iter().any(|network| network.name == observe_network));
        assert!(app.networks.is_none());
        assert_eq!(proxy.networks.as_ref().unwrap().len(), 1);
        assert_eq!(proxy.networks.as_ref().unwrap()[0].name, observe_network);
        assert!(proxy.is_managed_docker_proxy);
        assert!(proxy.binds.as_ref().unwrap().iter().any(|v| v.starts_with("/var/run/docker.sock:")));

        let generated = std::fs::read_to_string(
            crate::types::projects_dir().join(&project_id).join("docker-observe").join("haproxy.cfg"),
        )
        .unwrap();
        assert!(generated.contains("acl read_method method GET HEAD"));
        assert!(generated.contains("containers/[^/]+/(json|stats|logs)"));
        assert!(!generated.contains("/exec"));
        assert!(!generated.contains("/archive"));
        assert!(generated.contains("deny_status 403 unless read_method"));
        assert!(generated.contains("deny_status 403 unless observe_endpoint"));
        assert!(generated.contains("http-reuse always"));
        assert!(generated.contains("server docker /var/run/docker.sock pool-max-conn 16"));

        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(project_id));
    }

    #[test]
    fn adopted_volumes_mount_verbatim() {
        let yaml = "services:
  db:
    image: postgres:16
    volumes:
      - pgdata:/var/lib/postgresql/data
      - ./data:/data
x-litebin:
  adopted-volumes:
    - pgdata
";
        let plan = build_compose_run_plan(yaml, "proj", &[], None, false).unwrap();
        let cfg = plan.configs.iter().find(|c| c.service_name == "db").unwrap();
        let binds = cfg.binds.clone().unwrap();
        // Adopted named volume: verbatim, not scoped to litebin_proj_pgdata.
        assert!(binds.contains(&"pgdata:/var/lib/postgresql/data".to_string()), "binds: {binds:?}");
        assert!(!binds.iter().any(|b| b.starts_with("litebin_proj_")), "binds: {binds:?}");
        // Non-adopted relative bind still scopes under the project dir.
        assert!(binds.contains(&"projects/proj/data:/data".to_string()), "binds: {binds:?}");
    }

    #[test]
    fn scoped_volumes_without_metadata() {
        let yaml = "services:
  db:
    image: postgres:16
    volumes:
      - pgdata:/var/lib/postgresql/data
";
        let plan = build_compose_run_plan(yaml, "proj", &[], None, false).unwrap();
        let cfg = plan.configs.iter().find(|c| c.service_name == "db").unwrap();
        let binds = cfg.binds.clone().unwrap();
        assert!(binds.contains(&"litebin_proj_pgdata:/var/lib/postgresql/data".to_string()), "binds: {binds:?}");
    }

    #[test]
    fn env_file_pairs_append_after_runtime_env() {
        let project_id = format!(
            "envfile-test-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = crate::types::projects_dir().join(&project_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("api.env"), "API_KEY=from-file\nSHARED=from-file\n").unwrap();

        let yaml = r#"
services:
  web:
    image: example/web
    env_file: api.env
  other:
    image: example/other
"#;
        // extra_env (runtime env) also defines SHARED; env_file must win for the
        // env_file service but leave the other service untouched.
        let extra_env = vec!["SHARED=from-runtime".to_string()];
        let plan = build_compose_run_plan(yaml, &project_id, &extra_env, None, false).unwrap();

        let web = plan.configs.iter().find(|c| c.service_name == "web").unwrap();
        let web_pos = |key: &str| web.env.iter().position(|v| v.starts_with(key)).unwrap();
        assert_eq!(web.env[web_pos("API_KEY")], "API_KEY=from-file");
        // env_file entry comes after the runtime env entry → wins at create time.
        assert!(web_pos("SHARED=from-file") > web_pos("SHARED=from-runtime"));

        let other = plan.configs.iter().find(|c| c.service_name == "other").unwrap();
        assert_eq!(other.env, vec!["SHARED=from-runtime".to_string()]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn env_file_missing_required_fails_only_strict() {
        let project_id = format!(
            "envfile-missing-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let yaml = "services:\n  web:\n    image: example/web\n    env_file: nope.env\n";

        let lenient = build_compose_run_plan(yaml, &project_id, &[], None, false).unwrap();
        assert!(lenient.configs[0].env.is_empty());

        let err = build_compose_run_plan(yaml, &project_id, &[], None, true).err().expect("strict start must fail");
        assert!(err.to_string().contains("nope.env"), "err: {err}");

        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(project_id));
    }

    #[test]
    fn env_file_values_interpolate_from_runtime_env() {
        let project_id = format!(
            "envfile-interp-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = crate::types::projects_dir().join(&project_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.env"), "URL=postgres://${L8B_T_USER}@db:5432/app\n").unwrap();

        let yaml = "services:\n  web:\n    image: example/web\n    env_file: a.env\n";
        let extra_env = vec!["L8B_T_USER=app".to_string()];
        let plan = build_compose_run_plan(yaml, &project_id, &extra_env, None, false).unwrap();
        assert_eq!(
            plan.configs[0].env,
            vec!["L8B_T_USER=app".to_string(), "URL=postgres://app@db:5432/app".to_string()]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn env_file_values_reference_compose_environment() {
        let project_id = format!(
            "envfile-seeded-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = crate::types::projects_dir().join(&project_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.env"), "URL=postgres://${L8B_DB_HOST}:5432/app\n").unwrap();

        let yaml =
            "services:\n  web:\n    image: example/web\n    environment:\n      L8B_DB_HOST: db\n    env_file: a.env\n";
        let plan = build_compose_run_plan(yaml, &project_id, &[], None, false).unwrap();
        assert!(
            plan.configs[0].env.iter().any(|v| v == "URL=postgres://db:5432/app"),
            "env: {:?}",
            plan.configs[0].env
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compose_environment_null_inherits_runtime_env_instead_of_null_literal() {
        let project_id = format!(
            "envfile-null-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = crate::types::projects_dir().join(&project_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("api.env"), "INHERITED=from-env-file\n").unwrap();

        // `INHERITED:` is null in the environment map — docker resolves it from
        // the environment; it must never become the literal "null".
        let yaml = "services:\n  web:\n    image: example/web\n    environment:\n      INHERITED:\n      EXPLICIT: set\n    env_file: api.env\n";
        let extra_env = vec!["INHERITED=from-runtime".to_string()];
        let plan = build_compose_run_plan(yaml, &project_id, &extra_env, None, false).unwrap();
        let env = &plan.configs[0].env;
        assert!(!env.iter().any(|v| v.contains("null")), "no literal null values: {env:?}");
        assert!(env.iter().any(|v| v == "INHERITED=from-env-file"), "env_file beats inherited: {env:?}");
        assert!(env.iter().any(|v| v == "EXPLICIT=set"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compose_environment_beats_env_file_beats_runtime_env() {
        let project_id = format!(
            "envfile-precedence-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = crate::types::projects_dir().join(&project_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("api.env"), "BOTH=from-file\nSHARED=from-file\n").unwrap();

        // Every layer defines BOTH; runtime env + env_file define SHARED.
        let yaml = "services:\n  web:\n    image: example/web\n    environment:\n      BOTH: from-environment\n      ONLY_ENV: environ\n    env_file: api.env\n";
        let extra_env = vec!["BOTH=from-runtime".to_string(), "SHARED=from-runtime".to_string()];
        let plan = build_compose_run_plan(yaml, &project_id, &extra_env, None, false).unwrap();
        let env = &plan.configs[0].env;
        let pos = |needle: &str| env.iter().position(|v| v == needle).unwrap();
        assert_eq!(env[pos("SHARED=from-file")], "SHARED=from-file");
        // Docker precedence via last-entry-wins: environment > env_file > runtime env.
        assert!(pos("BOTH=from-environment") > pos("BOTH=from-file"));
        assert!(pos("BOTH=from-file") > pos("BOTH=from-runtime"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn docker_observe_grant_without_socket_request_does_not_start_proxy() {
        let yaml = "services:\n  app:\n    image: example/app\n";
        let mut plan = build_compose_run_plan(yaml, "observe-unused", &[], None, false).unwrap();
        assert!(!plan.inject_docker_observe_proxy("observe-unused").unwrap());
        assert!(!plan.service_order.iter().any(|name| name == crate::types::DOCKER_PROXY_SERVICE));
    }

    #[test]
    fn revoked_observation_removes_proxy_and_raw_workload_access() {
        let yaml = r#"
services:
  collector:
    image: registry.invalid/generic-collector:fixture
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
  unrelated:
    image: registry.invalid/generic-worker:fixture
"#;
        let mut granted = build_compose_run_plan(yaml, "observe-revoked", &[], None, false).unwrap();
        assert!(granted.inject_docker_observe_proxy("observe-revoked").unwrap());
        assert!(granted.service_order.iter().any(|service| service == crate::types::DOCKER_PROXY_SERVICE));

        let revoked = build_compose_run_plan(yaml, "observe-revoked", &[], None, false).unwrap();
        assert!(revoked.service_order.iter().all(|service| service != crate::types::DOCKER_PROXY_SERVICE));
        let collector = revoked.configs.iter().find(|config| config.service_name == "collector").unwrap();
        assert!(!collector.docker_observe);
        assert!(!collector.env.iter().any(|value| value.starts_with("DOCKER_HOST=")));
        assert!(crate::docker::sanitize_docker_socket_binds(collector.binds.as_ref().unwrap(), false,).is_empty());
        let unrelated = revoked.configs.iter().find(|config| config.service_name == "unrelated").unwrap();
        assert!(!unrelated.docker_observe);
        assert!(unrelated.binds.is_none());

        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join("observe-revoked"));
    }

    #[test]
    fn requester_names_come_from_bridged_and_host_socket_declarations() {
        let yaml = r#"
services:
  arbitrary-bridge-name:
    image: example/not-special
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
  arbitrary-host-name:
    image: example/also-not-special
    network_mode: host
    volumes:
      - /run/docker.sock:/run/docker.sock
  unrelated:
    image: example/not-an-observer
"#;
        let plan = build_compose_run_plan(yaml, "requester-names", &[], None, false).unwrap();

        assert_eq!(
            plan.docker_socket_requester_names(),
            std::collections::HashSet::from(["arbitrary-bridge-name".into(), "arbitrary-host-name".into(),])
        );
    }

    #[test]
    fn host_observer_uses_loopback_proxy_without_raw_ports() {
        let project_id = format!("host-observer-{}", std::process::id());
        let yaml = r#"
services:
  agent:
    image: example/host-agent
    network_mode: host
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
"#;
        let mut plan = build_compose_run_plan(yaml, &project_id, &[], None, false).unwrap();
        assert!(plan.configs[0].host_network);
        assert!(!plan.configs[0].allow_raw_ports);
        assert!(plan.configs[0].port.is_none());
        assert!(plan.inject_docker_observe_proxy(&project_id).unwrap());

        let workload = plan.configs.iter().find(|config| config.service_name == "agent").unwrap();
        assert!(workload.networks.is_none());
        assert!(!workload.env.iter().any(|value| value.starts_with("DOCKER_HOST=")));
        let proxy = plan.configs.iter().find(|config| config.is_managed_docker_proxy).unwrap();
        assert_eq!(proxy.port, Some(2375));
        assert!(!proxy.is_public);

        plan.inject_host_docker_proxy_endpoint(49152);
        let workload = plan.configs.iter().find(|config| config.service_name == "agent").unwrap();
        assert!(workload.env.iter().any(|value| value == "DOCKER_HOST=tcp://127.0.0.1:49152"));
        let mut targets = std::collections::HashSet::from(["unrelated".to_string()]);
        plan.expand_for_docker_proxy_replacement(&mut targets);
        assert!(targets.contains("agent"));
        assert!(targets.contains(crate::types::DOCKER_PROXY_SERVICE));

        plan.reuse_existing_docker_observe_proxy();
        assert!(!plan.service_order.iter().any(|name| name == crate::types::DOCKER_PROXY_SERVICE));
        assert!(plan.configs.iter().all(|config| !config.is_managed_docker_proxy));
        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(project_id));
    }

    #[test]
    fn background_host_observer_acceptance_preserves_full_security_run_plan() {
        for listen in [None, Some("LISTEN: \"45123\"\n")] {
            let project_id = format!("generic-host-observer-{}-{}", std::process::id(), listen.is_some());
            let yaml = format!(
                r#"
services:
  collector:
    image: registry.invalid/generic-host-agent:fixture
    network_mode: host
    environment:
      OUTBOUND_URL: https://receiver.invalid/v1/events
{listen}    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - ./agent-data:/var/lib/generic-agent
"#,
                listen = listen.map(|value| format!("      {value}")).unwrap_or_default(),
            );

            let (compose, report) =
                compose_bollard::analyze_compose_yaml_for_workload(&yaml, None, Some(&project_id), true).unwrap();
            assert!(report.ok, "findings: {:#?}", report.findings);
            assert_eq!(report.required_capabilities, vec!["docker-observe".to_string(), "host-network".to_string()]);
            assert!(compose.services["collector"].ports.is_none());
            assert_eq!(compose.detect_public_service().unwrap(), None);

            let mut plan = ComposeRunPlan::from_compose(&compose, &project_id, &[], None, false).unwrap();
            assert_eq!(plan.pub_service_name, None);
            let workload = &plan.configs[0];
            assert!(workload.host_network);
            assert!(!workload.is_public);
            assert_eq!(workload.port, None);
            assert!(!workload.allow_raw_ports);
            assert!(workload.networks.is_none());
            assert_eq!(
                workload.binds.as_ref().unwrap(),
                &vec![
                    "/var/run/docker.sock:/var/run/docker.sock:ro".to_string(),
                    format!("projects/{project_id}/agent-data:/var/lib/generic-agent"),
                ]
            );
            let compose_env = workload.bollard_create_body.as_ref().and_then(|body| body.env.as_ref()).unwrap();
            assert!(compose_env.iter().any(|value| value == "OUTBOUND_URL=https://receiver.invalid/v1/events"));
            assert_eq!(compose_env.iter().any(|value| value == "LISTEN=45123"), listen.is_some());

            let runtime_binds = crate::docker::sanitize_docker_socket_binds(workload.binds.as_ref().unwrap(), false);
            assert_eq!(runtime_binds, vec![format!("projects/{project_id}/agent-data:/var/lib/generic-agent")]);

            assert!(plan.inject_docker_observe_proxy(&project_id).unwrap());
            let workload = plan.configs.iter().find(|config| config.service_name == "collector").unwrap();
            assert!(workload.docker_observe);
            assert!(workload.host_network);
            assert!(workload.networks.is_none());
            assert!(!workload.env.iter().any(|value| value.starts_with("DOCKER_HOST=")));

            let proxy = plan.configs.iter().find(|config| config.is_managed_docker_proxy).unwrap();
            assert!(!proxy.host_network);
            assert!(!proxy.is_public);
            assert!(!proxy.allow_raw_ports);
            assert_eq!(proxy.port, Some(2375));
            assert_eq!(proxy.networks.as_ref().unwrap().len(), 1);
            assert_eq!(
                proxy.networks.as_ref().unwrap()[0].name,
                crate::types::docker_observe_network_name(&project_id, None)
            );
            let (port_key, binding) = crate::docker::managed_proxy_loopback_binding(proxy).unwrap();
            assert_eq!(port_key, "2375/tcp");
            assert_eq!(binding.host_ip.as_deref(), Some("127.0.0.1"));
            assert_eq!(binding.host_port.as_deref(), Some("0"));

            plan.inject_host_docker_proxy_endpoint(49161);
            let workload = plan.configs.iter().find(|config| config.service_name == "collector").unwrap();
            assert!(workload.env.iter().any(|value| value == "DOCKER_HOST=tcp://127.0.0.1:49161"));

            let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(project_id));
        }
    }

    #[test]
    fn reserved_proxy_service_name_is_rejected_by_run_plan() {
        let yaml = "services:\n  litebin-docker-proxy:\n    image: attacker/image\n";
        let error = match build_compose_run_plan(yaml, "reserved-name", &[], None, false) {
            Ok(_) => panic!("reserved proxy service name was accepted"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("reserved"));
    }

    #[test]
    fn single_image_socket_request_uses_observation_proxy() {
        let project = crate::types::Project {
            id: "single-observer".into(),
            user_id: "test".into(),
            name: None,
            description: None,
            is_background: true,
            image: Some("example/observer".into()),
            internal_port: None,
            mapped_port: None,
            container_id: None,
            node_id: None,
            status: crate::types::ProjectStatus::Stopped,
            cmd: None,
            memory_limit_mb: None,
            cpu_limit: None,
            custom_domain: None,
            volumes: crate::types::serialize_volumes(&[crate::types::VolumeMount {
                path: "/var/run/docker.sock".into(),
                name: Some("/var/run/docker.sock".into()),
            }]),
            auto_stop_enabled: false,
            auto_stop_timeout_mins: 0,
            auto_start_enabled: false,
            allow_raw_ports: false,
            allow_docker_access: false,
            last_active_at: None,
            service_count: None,
            service_summary: None,
            deploy_type: Some(crate::types::DeployType::Image),
            demo_parent_id: None,
            created_at: 0,
            updated_at: 0,
        };
        let config = crate::types::RunServiceConfig::from_project(&project, Vec::new());
        let mut plan = ComposeRunPlan::single_service(config);
        assert!(plan.inject_docker_observe_proxy(&project.id).unwrap());
        let workload = plan.configs.iter().find(|config| config.service_name == "web").unwrap();
        assert!(workload.docker_observe);
        assert_eq!(workload.networks.as_ref().unwrap().len(), 2);
        assert!(workload.env.iter().any(|value| value == "DOCKER_HOST=tcp://litebin-docker-proxy:2375"));
        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(&project.id));
    }

    #[tokio::test]
    #[ignore = "requires a local Docker daemon and pulls haproxy"]
    async fn live_haproxy_allows_observation_and_denies_mutation() {
        let project_id = format!("haproxy-policy-{}", std::process::id());
        let yaml = r#"
services:
  observer:
    image: alpine:3.20
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
"#;
        let mut plan = build_compose_run_plan(yaml, &project_id, &[], None, false).unwrap();
        assert!(plan.inject_docker_observe_proxy(&project_id).unwrap());
        let proxy = plan.configs.iter_mut().find(|config| config.is_managed_docker_proxy).unwrap();
        let config_path = std::fs::canonicalize(
            crate::types::projects_dir().join(&project_id).join("docker-observe").join("haproxy.cfg"),
        )
        .unwrap();
        let config_path = config_path.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        proxy.binds.as_mut().unwrap()[1] = format!("{config_path}:/usr/local/etc/haproxy/haproxy.cfg:ro");
        proxy.is_public = true;
        proxy.port = Some(2375);

        let mut docker = crate::docker::DockerManager::new("bridge".into(), 128 * 1024 * 1024, 0.25).unwrap();
        docker.detect_host_projects_dir().await;
        docker.pull_image_with_opts(crate::types::DOCKER_OBSERVE_PROXY_IMAGE, false).await.unwrap();
        docker.ensure_project_network(&project_id, None).await.unwrap();
        let observe_network = crate::types::docker_observe_network_name(&project_id, None);
        docker.ensure_named_network(&observe_network).await.unwrap();

        let (container_id, port) = docker.run_service_container(proxy).await.unwrap();
        let policy_result: anyhow::Result<_> = async {
            docker.wait_for_healthy(&container_id, true).await?;
            let client = reqwest::Client::new();
            let base = format!("http://127.0.0.1:{port}");
            let ping = client.get(format!("{base}/_ping")).send().await?;
            let version = client.get(format!("{base}/version")).send().await?;
            let mutation = client.post(format!("{base}/containers/create")).send().await?;
            let delete = client.delete(format!("{base}/containers/not-real")).send().await?;
            let unlisted = client.get(format!("{base}/images/json")).send().await?;
            Ok((ping.status(), version.status(), mutation.status(), delete.status(), unlisted.status()))
        }
        .await;

        let _ = docker.stop_container(&container_id).await;
        let _ = docker.remove_container(&container_id).await;
        let _ = docker.remove_named_network(&observe_network).await;
        let _ = docker.remove_project_network(&project_id, None).await;
        let _ = std::fs::remove_dir_all(crate::types::projects_dir().join(&project_id));

        let (ping, version, mutation, delete, unlisted) = policy_result.unwrap();
        assert!(ping.is_success());
        assert!(version.is_success());
        assert_eq!(mutation, reqwest::StatusCode::FORBIDDEN);
        assert_eq!(delete, reqwest::StatusCode::FORBIDDEN);
        assert_eq!(unlisted, reqwest::StatusCode::FORBIDDEN);
    }
}
