use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Parsed representation of a docker-compose.yaml file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposeFile {
    #[serde(default)]
    pub services: HashMap<String, ComposeService>,
    /// LiteBin import metadata (`x-litebin:` top-level key). Written by
    /// scan/import when adopting existing containers.
    #[serde(rename = "x-litebin", default)]
    pub x_litebin: XLiteBin,
}

/// `x-litebin:` import metadata. `adopted-volumes` lists the original Docker
/// volume names recorded at import — they are mounted verbatim (never scoped
/// to `litebin_{project}_`) so the adopted data survives every recreate, and
/// they are excluded from project-delete cleanup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct XLiteBin {
    #[serde(rename = "adopted-volumes", default)]
    pub adopted_volumes: std::collections::HashSet<String>,
}

impl ComposeFile {
    /// Services treated as one-shot: those another service depends on with
    /// `condition: service_completed_successfully`, plus any explicitly marked
    /// with the `litebin.oneshot=true` label (fire-and-forget init tasks that
    /// nothing waits on).
    pub fn oneshot_service_names(&self) -> std::collections::HashSet<String> {
        let mut names = std::collections::HashSet::new();
        for (name, svc) in &self.services {
            if svc.is_oneshot_by_label() {
                names.insert(name.clone());
            }
        }
        for service in self.services.values() {
            for (dep, cond) in service.dependency_conditions() {
                if cond == "service_completed_successfully" {
                    names.insert(dep);
                }
            }
        }
        names
    }

    /// Original Docker volume names adopted at import — mount verbatim,
    /// never scope, never delete (see `XLiteBin`).
    pub fn adopted_volume_names(&self) -> &std::collections::HashSet<String> {
        &self.x_litebin.adopted_volumes
    }
}

/// A single service from docker-compose.yaml.
/// Fields are kept as Option<String> / Option<Vec<String>> to match compose format.
/// `#[serde(flatten)]` captures unknown fields silently.
/// Build configuration from a compose service.
/// Supports both string form (`build: ./api`) and object form (`build: { context: ./api, dockerfile: Dockerfile.dev }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BuildConfig {
    /// Simple string path: `build: ./api`
    Path(String),
    /// Object form with context, dockerfile, args, etc.
    Object {
        context: Option<String>,
        dockerfile: Option<String>,
        #[serde(default)]
        args: HashMap<String, serde_yaml::Value>,
    },
    #[default]
    None,
}

/// A single `env_file` entry: short string form (`- ./default.env`) or long
/// object form (`- path: ./default.env, required: true`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvFileEntry {
    /// Short form: `env_file: ./default.env`
    Path(String),
    /// Long form with per-file attributes.
    Object {
        path: String,
        #[serde(default = "default_true")]
        required: bool,
        /// `raw` skips `${VAR}` interpolation of values (they are used as-is).
        format: Option<String>,
    },
}

/// `env_file` attribute: single string or a list of files.
/// List entries are processed top-down; the last file wins for duplicate keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvFileConfig {
    /// `env_file: .env`
    Path(String),
    /// `env_file: [./a.env, { path: ./b.env, required: false }]`
    List(Vec<EnvFileEntry>),
}

fn default_true() -> bool {
    true
}

/// Upper bound for expanded port ranges ("3000-3005"); guards runaway specs.
const PORT_RANGE_MAX: usize = 128;

/// Deserialize `ports:` accepting both the short string syntax and the long
/// mapping syntax, normalizing everything to short-syntax strings so the rest
/// of the pipeline (port_specs, strip, compat analysis) sees one form.
/// Numeric ranges are expanded per side.
fn deserialize_ports<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let entries: Option<Vec<serde_yaml::Value>> = Option::deserialize(deserializer)?;
    let Some(entries) = entries else { return Ok(None) };

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let spec = match entry {
            serde_yaml::Value::String(spec) => spec,
            serde_yaml::Value::Mapping(map) => long_syntax_port_spec(&map).map_err(serde::de::Error::custom)?,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "ports entries must be strings or long-syntax mappings, got {other:?}"
                )));
            }
        };
        match expand_port_spec(&spec) {
            Some(specs) => out.extend(specs),
            None => return Err(serde::de::Error::custom(format!("invalid ports entry '{spec}'"))),
        }
    }
    Ok(Some(out))
}

/// Build the short-syntax equivalent of one long-syntax (`target:`/`published:`)
/// port entry. `host_ip`, `mode`, and `app_protocol` are ignored — the host
/// side only matters when `published` is present, matching short-syntax
/// handling downstream.
fn long_syntax_port_spec(map: &serde_yaml::Mapping) -> Result<String, String> {
    let key = |name: &str| map.get(serde_yaml::Value::String(name.to_string()));
    let num_or_str = |v: &serde_yaml::Value| -> Option<String> {
        match v {
            serde_yaml::Value::String(s) => Some(s.clone()),
            serde_yaml::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    };
    let target =
        key("target").and_then(num_or_str).ok_or_else(|| "ports: long syntax requires 'target'".to_string())?;
    let protocol = key("protocol").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "tcp".into());
    match key("published").and_then(num_or_str) {
        Some(published) => Ok(format!("{}:{}/{}", published, target, protocol)),
        None => Ok(format!("{}/{}", target, protocol)),
    }
}

/// Expand a short-syntax port spec, expanding `a-b` ranges on either side.
/// Specs without ranges pass through verbatim. Returns `None` for malformed
/// specs or mismatched ranges (the host side must be a single port or an
/// equal-length range, like Docker).
fn expand_port_spec(spec: &str) -> Option<Vec<String>> {
    if !spec.contains('-') {
        return Some(vec![spec.to_string()]);
    }
    let (core, proto) = match spec.rsplit_once('/') {
        Some((c, pr @ ("tcp" | "udp"))) => (c, pr),
        _ => (spec, "tcp"),
    };
    let parts: Vec<&str> = core.split(':').collect();
    let (host, container) = match parts.len() {
        1 => (None, parts[0]),
        2 => (Some(parts[0]), parts[1]),
        // IP:HOST:CONTAINER — the host IP is dropped, matching port_specs.
        3 => (Some(parts[1]), parts[2]),
        _ => return None,
    };
    let container_ports = expand_port_number(container)?;
    match host {
        None => Some(container_ports.iter().map(|p| format!("{p}/{proto}")).collect()),
        Some(host) => {
            let host_ports = expand_port_number(host)?;
            if host_ports.len() != container_ports.len() {
                return None;
            }
            Some(host_ports.iter().zip(container_ports.iter()).map(|(h, c)| format!("{h}:{c}/{proto}")).collect())
        }
    }
}

/// Expand "3000" / "3000-3005" into the listed ports.
fn expand_port_number(s: &str) -> Option<Vec<u16>> {
    let s = s.trim();
    if let Some((start, end)) = s.split_once('-') {
        let start: u16 = start.trim().parse().ok()?;
        let end: u16 = end.trim().parse().ok()?;
        if end < start || (end - start) as usize >= PORT_RANGE_MAX {
            return None;
        }
        Some((start..=end).collect())
    } else {
        let port: u16 = s.parse().ok()?;
        Some(vec![port])
    }
}

/// Flat description of one `env_file` entry, normalized across YAML forms.
#[derive(Debug, Clone)]
pub struct EnvFileSpec {
    /// Path as written in the compose file (relative to the compose file's directory).
    pub path: String,
    /// Missing file is an error when `true` (the default), silently skipped when `false`.
    pub required: bool,
    /// `format:` as written — `None`/`"raw"` are supported, anything else is
    /// rejected by the loader (matching Docker's format registry).
    pub format: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComposeService {
    pub image: Option<String>,
    pub build: Option<BuildConfig>,

    pub command: Option<serde_yaml::Value>,
    pub entrypoint: Option<serde_yaml::Value>,
    pub working_dir: Option<String>,
    pub user: Option<String>,

    pub environment: Option<serde_yaml::Value>,
    pub env_file: Option<EnvFileConfig>,
    pub labels: Option<serde_yaml::Value>,

    #[serde(default, deserialize_with = "deserialize_ports")]
    pub ports: Option<Vec<String>>,
    pub depends_on: Option<serde_yaml::Value>,
    pub volumes: Option<Vec<String>>,
    pub healthcheck: Option<serde_yaml::Value>,

    pub shm_size: Option<String>,
    pub tmpfs: Option<serde_yaml::Value>,
    pub read_only: Option<bool>,
    pub extra_hosts: Option<Vec<String>>,

    pub memory: Option<serde_yaml::Value>,
    pub cpus: Option<serde_yaml::Value>,

    pub cap_add: Option<Vec<String>>,
    pub cap_drop: Option<Vec<String>>,

    pub stdin_open: Option<bool>,
    pub tty: Option<bool>,
    pub restart: Option<String>,

    #[serde(flatten)]
    pub extra: HashMap<String, serde_yaml::Value>,
}

impl ComposeService {
    pub fn network_mode(&self) -> Option<&str> {
        self.extra.get("network_mode").and_then(serde_yaml::Value::as_str)
    }

    pub fn uses_host_network(&self) -> bool {
        self.network_mode() == Some("host")
    }

    /// Get the build context directory (e.g. `./api` from `build: ./api`).
    /// Returns None if the service uses `image:` instead of `build:`.
    pub fn build_context(&self) -> Option<&str> {
        self.build.as_ref().and_then(|b| match b {
            BuildConfig::Path(p) => Some(p.as_str()),
            BuildConfig::Object { context, .. } => context.as_deref(),
            BuildConfig::None => None,
        })
    }

    /// Get the custom Dockerfile path relative to context (e.g. `Dockerfile.dev`).
    /// Returns None if using the default `Dockerfile`.
    pub fn build_dockerfile(&self) -> Option<&str> {
        self.build.as_ref().and_then(|b| match b {
            BuildConfig::Path(_) => None,
            BuildConfig::Object { dockerfile, .. } => dockerfile.as_deref(),
            BuildConfig::None => None,
        })
    }

    /// Normalized `env_file` entries in declaration order.
    pub fn env_file_specs(&self) -> Vec<EnvFileSpec> {
        match &self.env_file {
            None => Vec::new(),
            Some(EnvFileConfig::Path(p)) => {
                vec![EnvFileSpec { path: p.clone(), required: true, format: None }]
            }
            Some(EnvFileConfig::List(entries)) => entries
                .iter()
                .map(|e| match e {
                    EnvFileEntry::Path(p) => EnvFileSpec { path: p.clone(), required: true, format: None },
                    EnvFileEntry::Object { path, required, format } => {
                        EnvFileSpec { path: path.clone(), required: *required, format: format.clone() }
                    }
                })
                .collect(),
        }
    }

    /// Parse `depends_on` into a Vec<String>.
    /// Compose format: either a list of strings or a map of service→condition.
    pub fn dependency_names(&self) -> Vec<String> {
        match &self.depends_on {
            None => Vec::new(),
            Some(serde_yaml::Value::Sequence(list)) => {
                list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
            }
            Some(serde_yaml::Value::Mapping(map)) => {
                map.keys().filter_map(|k| k.as_str().map(|s| s.to_string())).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Parse `depends_on` into (dep_name, condition) pairs.
    /// Short form `depends_on: [api]` defaults to "service_started".
    /// Map form `{ postgres: { condition: service_healthy } }` preserves the condition.
    pub fn dependency_conditions(&self) -> Vec<(String, String)> {
        match &self.depends_on {
            None => Vec::new(),
            Some(serde_yaml::Value::Sequence(list)) => {
                list.iter().filter_map(|v| v.as_str().map(|s| (s.to_string(), "service_started".to_string()))).collect()
            }
            Some(serde_yaml::Value::Mapping(map)) => map
                .iter()
                .filter_map(|(k, v)| {
                    let name = k.as_str()?.to_string();
                    let condition = v.get("condition").and_then(|c| c.as_str()).unwrap_or("service_started");
                    Some((name, condition.to_string()))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Parse `environment` into a Vec<"KEY=VALUE">.
    /// Handles both `KEY: VALUE` (map) and `KEY=VALUE` (list) formats.
    /// A null map value (`KEY:`) is omitted — per the Compose spec it means
    /// "resolve from the environment, unset if unresolvable", never the
    /// literal string "null".
    pub fn env_list(&self) -> Vec<String> {
        match &self.environment {
            None => Vec::new(),
            Some(serde_yaml::Value::Sequence(list)) => {
                list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
            }
            Some(serde_yaml::Value::Mapping(map)) => map
                .iter()
                .filter_map(|(k, v)| {
                    let key = k.as_str()?;
                    if v.is_null() {
                        // `KEY:` (null map value) inherits from the runtime
                        // environment — emit a bare entry so compose_run's
                        // bare-key fill applies.
                        return Some(key.to_string());
                    }
                    let val = match v.as_str() {
                        Some(s) => s.to_string(),
                        None => serde_yaml::to_string(v).ok()?.trim_end().to_string(),
                    };
                    Some(format!("{}={}", key, val))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Parse `command` into a Vec<String> (shell form or exec form).
    pub fn cmd_list(&self) -> Option<Vec<String>> {
        match &self.command {
            None => None,
            Some(serde_yaml::Value::String(s)) => Some(shlex::split(s).unwrap_or_else(|| vec![s.clone()])),
            Some(serde_yaml::Value::Sequence(list)) => {
                Some(list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            }
            _ => None,
        }
    }

    /// Parse `entrypoint` into a Vec<String> (exec form or shell form).
    pub fn entrypoint_list(&self) -> Option<Vec<String>> {
        match &self.entrypoint {
            None => None,
            Some(serde_yaml::Value::String(s)) => Some(shlex::split(s).unwrap_or_else(|| vec![s.clone()])),
            Some(serde_yaml::Value::Sequence(list)) => {
                Some(list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            }
            _ => None,
        }
    }

    /// Container ports: `(container_port, protocol)`. Drops any host remap.
    pub fn exposed_ports(&self) -> Vec<(u16, String)> {
        self.port_specs().into_iter().map(|(cport, proto, _host)| (cport, proto)).collect()
    }

    /// Like `exposed_ports` but keeps an explicit host port when given
    /// (`HOST:CONTAINER[/proto]`, also `IP:HOST:CONTAINER`).
    pub fn port_specs(&self) -> Vec<(u16, String, Option<u16>)> {
        let mut result = Vec::new();
        if let Some(ports) = &self.ports {
            for p in ports {
                let s = p.as_str();
                let (core, proto) = match s.rsplit_once('/') {
                    Some((c, pr @ ("tcp" | "udp"))) => (c, pr),
                    _ => (s, "tcp"),
                };
                // The host port is the second-to-last colon segment, if any.
                let parts: Vec<&str> = core.split(':').collect();
                let (host, container) = match parts.len() {
                    1 => (None, parts[0]),
                    2 => (Some(parts[0]), parts[1]),
                    _ => (Some(parts[parts.len() - 2]), parts[parts.len() - 1]),
                };
                if let Ok(cport) = container.parse::<u16>() {
                    let host_port = host.and_then(|h| h.parse::<u16>().ok());
                    result.push((cport, proto.to_string(), host_port));
                }
            }
        }
        result
    }

    /// Parse `tmpfs` into a HashMap</mount/point, options>.
    /// Handles both string and map formats.
    pub fn tmpfs_map(&self) -> HashMap<String, String> {
        let mut result = HashMap::new();
        if let Some(tmpfs) = &self.tmpfs {
            match tmpfs {
                serde_yaml::Value::String(s) => {
                    // Simple "/tmp" (no options) or "/tmp:size=100m" (with options)
                    if let Some((path, opts)) = s.split_once(':') {
                        result.insert(path.trim().to_string(), opts.trim().to_string());
                    } else {
                        result.insert(s.trim().to_string(), String::new());
                    }
                }
                serde_yaml::Value::Mapping(map) => {
                    for (k, v) in map {
                        if let (Some(path), Some(opts)) = (k.as_str(), v.as_str()) {
                            result.insert(path.to_string(), opts.to_string());
                        }
                    }
                }
                serde_yaml::Value::Sequence(list) => {
                    for item in list {
                        if let Some(s) = item.as_str() {
                            if let Some((path, opts)) = s.split_once(':') {
                                result.insert(path.trim().to_string(), opts.trim().to_string());
                            } else {
                                result.insert(s.trim().to_string(), String::new());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        result
    }

    /// Parse `memory` string like "512m", "1g", "256MB" into bytes.
    pub fn memory_bytes(&self) -> Option<u64> {
        self.memory.as_ref().and_then(|v| {
            let s = v.as_str()?;
            parse_memory_size(s)
        })
    }

    /// Parse `cpus` into nano_cpus value for Docker API.
    pub fn nano_cpus(&self) -> Option<i64> {
        self.cpus.as_ref().and_then(|v| {
            let cpus = v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))?;
            float_to_i64(cpus * 1_000_000_000.0)
        })
    }

    /// User-declared labels as a map, accepting both the map form and the
    /// `KEY=VALUE` list form. LiteBin-reserved prefixes (`litebin.*`,
    /// `com.docker.compose.*`) are filtered out — those belong to the platform
    /// (`litebin.public` / `litebin.oneshot` are behavior keys read at parse
    /// time, not container labels).
    pub fn labels_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let Some(labels) = &self.labels else { return out };
        let reserved = |key: &str| key.starts_with("litebin.") || key.starts_with("com.docker.compose.");
        match labels {
            serde_yaml::Value::Mapping(map) => {
                for (k, v) in map {
                    let Some(key) = k.as_str() else { continue };
                    if reserved(key) {
                        continue;
                    }
                    let value = match v {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    out.insert(key.to_string(), value);
                }
            }
            serde_yaml::Value::Sequence(list) => {
                for v in list {
                    if let Some(entry) = v.as_str()
                        && let Some((key, value)) = entry.split_once('=')
                        && !reserved(key)
                    {
                        out.insert(key.to_string(), value.to_string());
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// Check if this service has the label `litebin.public=true`.
    pub fn is_public_by_label(&self) -> bool {
        match &self.labels {
            None => false,
            Some(serde_yaml::Value::Mapping(map)) => {
                map.iter().any(|(k, v)| k.as_str() == Some("litebin.public") && v.as_str() == Some("true"))
            }
            Some(serde_yaml::Value::Sequence(list)) => {
                list.iter().any(|v| v.as_str().map(|s| s == "litebin.public=true").unwrap_or(false))
            }
            _ => false,
        }
    }

    /// Explicitly marked as a one-shot via `litebin.oneshot=true`.
    pub fn is_oneshot_by_label(&self) -> bool {
        match &self.labels {
            None => false,
            Some(serde_yaml::Value::Mapping(map)) => {
                map.iter().any(|(k, v)| k.as_str() == Some("litebin.oneshot") && v.as_str() == Some("true"))
            }
            Some(serde_yaml::Value::Sequence(list)) => {
                list.iter().any(|v| v.as_str().map(|s| s == "litebin.oneshot=true").unwrap_or(false))
            }
            _ => false,
        }
    }
}

/// `value` truncated toward zero, or `None` when it is not finite or lies outside the type's range.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn float_to_i64(value: f64) -> Option<i64> {
    (value >= i64::MIN as f64 && value < i64::MAX as f64).then_some(value as i64)
}

/// `value` truncated toward zero, or `None` when it is not finite or lies outside the type's range.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn float_to_u64(value: f64) -> Option<u64> {
    (value >= 0.0 && value < u64::MAX as f64).then_some(value as u64)
}

/// Parse a memory size string like "512m", "1g", "256MB", "2GB" into bytes.
fn parse_memory_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num_str, multiplier) = if let Some(rest) = s.strip_suffix("gb") {
        (rest, 1024u64 * 1024 * 1024)
    } else if let Some(rest) = s.strip_suffix("g") {
        (rest, 1024u64 * 1024 * 1024)
    } else if let Some(rest) = s.strip_suffix("mb") {
        (rest, 1024u64 * 1024)
    } else if let Some(rest) = s.strip_suffix("m") {
        (rest, 1024u64 * 1024)
    } else if let Some(rest) = s.strip_suffix("kb") {
        (rest, 1024u64)
    } else if let Some(rest) = s.strip_suffix("k") {
        (rest, 1024u64)
    } else if let Some(rest) = s.strip_suffix('b') {
        (rest, 1)
    } else {
        (s, 1)
    };
    let num: f64 = num_str.trim().parse().ok()?;
    float_to_u64(num * multiplier as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_litebin_adopted_volumes_parse() {
        let compose: ComposeFile = serde_yaml::from_str(
            "services:
  web:
    image: nginx
x-litebin:
  adopted-volumes:
    - myapp_pgdata
    - myapp_redis
",
        )
        .unwrap();
        assert!(compose.adopted_volume_names().contains("myapp_pgdata"));
        assert!(compose.adopted_volume_names().contains("myapp_redis"));
        assert_eq!(compose.adopted_volume_names().len(), 2);

        // Absent metadata → empty set (plain compose files unaffected).
        let plain: ComposeFile = serde_yaml::from_str(
            "services:
  web:
    image: nginx
",
        )
        .unwrap();
        assert!(plain.adopted_volume_names().is_empty());
    }

    #[test]
    fn env_list_null_map_value_is_bare_inherit_entry() {
        let svc: ComposeService =
            serde_yaml::from_str("image: nginx\nenvironment:\n  A: b\n  INHERITED:\n  OTHER: null-literal").unwrap();
        let env = svc.env_list();
        assert!(env.contains(&"A=b".to_string()), "env: {env:?}");
        // `INHERITED:` (null) → bare entry so compose_run fills it from the
        // runtime env; the string "null-literal" stays a plain value.
        assert!(env.contains(&"INHERITED".to_string()), "env: {env:?}");
        assert!(env.contains(&"OTHER=null-literal".to_string()), "env: {env:?}");
    }

    #[test]
    fn ports_long_syntax_with_published_and_protocol() {
        let svc: ComposeService =
            serde_yaml::from_str("image: nginx\nports:\n  - target: 3000\n    published: 8080\n    protocol: udp")
                .unwrap();
        assert_eq!(svc.ports.unwrap(), vec!["8080:3000/udp".to_string()]);
    }

    #[test]
    fn ports_long_syntax_without_published_is_container_only() {
        // The form `strip_host_port_bindings` produces for long syntax.
        let svc: ComposeService =
            serde_yaml::from_str("image: nginx\nports:\n  - target: 8080\n    protocol: tcp").unwrap();
        assert_eq!(svc.ports.unwrap(), vec!["8080/tcp".to_string()]);
    }

    #[test]
    fn ports_long_syntax_ignores_host_ip_mode_app_protocol() {
        let svc: ComposeService = serde_yaml::from_str(
            "image: nginx\nports:\n  - target: 80\n    published: 8080\n    host_ip: 127.0.0.1\n    mode: host\n    app_protocol: http",
        )
        .unwrap();
        assert_eq!(svc.ports.unwrap(), vec!["8080:80/tcp".to_string()]);
    }

    #[test]
    fn ports_long_syntax_requires_target() {
        let err = serde_yaml::from_str::<ComposeService>("image: nginx\nports:\n  - published: 8080").unwrap_err();
        assert!(err.to_string().contains("target"));
    }

    #[test]
    fn ports_short_syntax_ranges_expand() {
        let svc: ComposeService =
            serde_yaml::from_str("image: nginx\nports:\n  - \"3000-3002\"\n  - \"8000-8001:9000-9001/udp\"").unwrap();
        assert_eq!(svc.ports.unwrap(), vec!["3000/tcp", "3001/tcp", "3002/tcp", "8000:9000/udp", "8001:9001/udp"]);
    }

    #[test]
    fn ports_range_length_mismatch_errors() {
        assert!(serde_yaml::from_str::<ComposeService>("image: nginx\nports:\n  - \"8000-8002:9000-9001\"").is_err());
        // A single host port cannot map a container range.
        assert!(serde_yaml::from_str::<ComposeService>("image: nginx\nports:\n  - \"80:3000-3002\"").is_err());
    }

    #[test]
    fn ports_plain_short_syntax_passes_through_untouched() {
        let svc: ComposeService =
            serde_yaml::from_str("image: nginx\nports:\n  - \"127.0.0.1:8081:8081\"\n  - \"9090/udp\"").unwrap();
        assert_eq!(svc.ports.unwrap(), vec!["127.0.0.1:8081:8081".to_string(), "9090/udp".to_string()]);
    }

    #[test]
    fn env_file_specs_string_form() {
        let svc: ComposeService = serde_yaml::from_str("image: nginx\nenv_file: .env").unwrap();
        let specs = svc.env_file_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].path, ".env");
        assert!(specs[0].required);
        assert_eq!(specs[0].format, None);
    }

    #[test]
    fn env_file_specs_list_of_strings() {
        let svc: ComposeService = serde_yaml::from_str("image: nginx\nenv_file:\n  - ./a.env\n  - ./b.env").unwrap();
        let specs = svc.env_file_specs();
        assert_eq!(specs.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(), vec!["./a.env", "./b.env"]);
        assert!(specs.iter().all(|s| s.required && s.format.is_none()));
    }

    #[test]
    fn env_file_specs_long_syntax() {
        let svc: ComposeService = serde_yaml::from_str(
            "image: nginx\nenv_file:\n  - path: ./default.env\n    required: true\n  - path: ./optional.env\n    required: false\n    format: raw",
        )
        .unwrap();
        let specs = svc.env_file_specs();
        assert_eq!(specs.len(), 2);
        assert!(specs[0].required && specs[0].format.is_none());
        assert!(!specs[1].required && specs[1].format.as_deref() == Some("raw"));
    }

    #[test]
    fn env_file_specs_absent() {
        let svc: ComposeService = serde_yaml::from_str("image: nginx").unwrap();
        assert!(svc.env_file_specs().is_empty());
        // env_file must not leak into `extra`
        assert!(!svc.extra.contains_key("env_file"));
    }
}
