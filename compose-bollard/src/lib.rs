#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod compat;
pub mod error;
pub mod interpolate;
pub mod mapping;
pub mod naming;
pub mod parse;
pub mod strip;
pub mod validate;

pub use compat::{
    CompatibilityFinding, CompatibilityReport, FindingDisposition, analyze_compose, analyze_compose_for_workload,
    analyze_compose_yaml, analyze_compose_yaml_for_workload, analyze_compose_yaml_for_workload_with_env,
};
pub use error::{ComposeError, Result};
pub use mapping::{BollardMappingOptions, ComposeBollardConfig};
pub use naming::{bind_source_exposes_docker_socket, container_name, is_docker_socket_source, project_network_name};
pub use parse::{ComposeFile, ComposeService};
pub use strip::{HostPortStrip, strip_host_port_bindings};

/// Parse a docker-compose.yaml string into a ComposeFile.
pub struct ComposeParser;

impl ComposeParser {
    /// Parse a compose YAML string without variable interpolation.
    pub fn parse(yaml: &str) -> Result<ComposeFile> {
        let compose: ComposeFile = serde_yaml::from_str(yaml)?;
        Ok(compose)
    }

    /// Parse a compose YAML string with variable interpolation.
    ///
    /// Supports `${VAR}`, `${VAR:-default}`, `${VAR:+alternate}`, `${VAR:?msg}`,
    /// `$VAR`, and `$$`. Variables are resolved from: (1) the compose file's own
    /// `environment` sections, (2) `extra_env` KEY=VALUE strings (e.g. from `.env`
    /// files), (3) system environment.
    ///
    /// `strict` controls `${VAR:?msg}`: pass `true` only where the full env is known
    /// (on the node, with its `.env` loaded); pass `false` for central validation,
    /// which has no access to runtime secrets.
    pub fn parse_with_interpolation(yaml: &str, extra_env: &[String], strict: bool) -> Result<ComposeFile> {
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml)?;

        // Pre-extract environment values from the compose itself (they define the values,
        // so they should NOT be interpolated themselves but used to interpolate other fields).
        let compose_env = interpolate::extract_compose_env(&value);

        // Env precedence (high → low): compose literals > extra_env (.env) > system env.
        let mut env = interpolate::build_env_map(extra_env);
        env.extend(compose_env);

        interpolate::interpolate(&mut value, &env, strict)?;

        let compose: ComposeFile = serde_yaml::from_value(value)?;
        Ok(compose)
    }
}
