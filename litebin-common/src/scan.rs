use serde::{Deserialize, Serialize};

use crate::types::DeployType;

/// A group of foreign (non-LiteBin-managed) containers discovered during a scan.
/// Either a Docker Compose project (all its services) or a single standalone container.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScanGroup {
    /// Docker Compose project name, or container name for standalone containers.
    pub group_key: String,
    /// Sanitised, DNS-safe project ID suggested for import.
    pub suggested_project_id: String,
    pub deploy_type: DeployType,
    /// Value of `com.docker.compose.project.working_dir` label, if present.
    pub compose_working_dir: Option<String>,
    /// True if a compose.yaml / docker-compose.yml was found at `compose_working_dir`.
    pub compose_file_found: bool,
    /// True if a `.env` file was found at `compose_working_dir`.
    pub env_file_found: bool,
    pub containers: Vec<ScanContainer>,
}

/// Reason shown when a container cannot be adopted in place and needs a
/// restart + recreate at import (with the user's consent).
pub const SOCKET_RECREATE_REASON: &str =
    "mounts the Docker socket — recreated with LiteBin's read-only Docker proxy (grants docker-observe)";

/// A single container within a `ScanGroup`.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScanContainer {
    pub container_id: String,
    pub original_name: String,
    /// Service name from `com.docker.compose.service` label, or "web" for standalone.
    pub service_name: String,
    pub image: String,
    /// Docker state: "running", "exited", "paused", etc.
    pub state: String,
    pub ports: Vec<ScannedPort>,
    pub volumes: Vec<ScannedVolume>,
    /// True for the container most likely intended as the public-facing service
    /// (has external port bindings; lowest internal port wins if multiple qualify).
    pub suggested_public: bool,
    /// True if the image was built locally (no registry host, no namespace).
    /// Such projects can be imported but cannot be re-pulled by LiteBin on redeploy.
    pub image_is_local: bool,
    /// Container `Cmd` — carried into the reconstructed compose `command:`.
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Container `Entrypoint` — carried into the reconstructed compose `entrypoint:`.
    #[serde(default)]
    pub entrypoint: Vec<String>,
    /// Restart policy in compose form (`always`, `unless-stopped`,
    /// `on-failure[:N]`); docker's default ("no") is omitted.
    #[serde(default)]
    pub restart: Option<String>,
    /// `--network` mode; only `host` is meaningful downstream (other modes
    /// recreate on the managed bridge). Docker's default ("bridge") is omitted.
    #[serde(default)]
    pub network_mode: Option<String>,
    /// Container labels — carried into the reconstructed compose `labels:`
    /// (reserved prefixes filtered at emission).
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    /// Conditions that prevent adopting this container in place; importing it
    /// requires consent to stop + recreate it (sanitized). Empty = adoptable.
    #[serde(default)]
    pub recreate_reasons: Vec<String>,
    /// `docker run` settings the import does not carry — short flag notes
    /// ("--privileged", "--sysctls (2)"). They recreate with LiteBin defaults;
    /// the import review lists them per service. Empty = the carry set
    /// covers everything the container uses. Display-only data: the notes
    /// apply to the reconstructed compose (single containers, or a compose
    /// group whose file is unreachable), not to adopt-in-place.
    #[serde(default)]
    pub best_effort: Vec<String>,
}

/// A port binding on a scanned container.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScannedPort {
    /// Container-side port.
    pub internal: u16,
    /// Host-side mapped port (None if not published).
    pub external: Option<u16>,
    pub protocol: String,
}

/// A volume mount on a scanned container.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScannedVolume {
    /// Resolved host-side source path (bind mount) or Docker volume name.
    pub source: String,
    /// Container-side destination path.
    pub destination: String,
    /// "bind" or "volume".
    pub volume_type: String,
}

/// True when an image is definitely not pullable from a registry. Only the
/// `sha256:` digest case is definitive (locally built, unnamed); bare names
/// (`myapp`, `nginx`) may be either, so they report false — the scan adds the
/// compose build-label and `<project>-<service>` naming signals on top.
pub fn is_local_image(image: &str) -> bool {
    image.starts_with("sha256:")
}

/// The combined result from `GET /scan?node_id=all`.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScanResult {
    pub local: Vec<ScanGroup>,
    /// Map of node_id → groups found on that agent node.
    pub nodes: std::collections::HashMap<String, Vec<ScanGroup>>,
}

/// Convert a raw string (container name, compose project name) into a DNS-safe project ID.
pub fn sanitize_project_id(name: &str) -> String {
    let lower = name.to_lowercase();
    // Replace anything that isn't [a-z0-9] with '-'
    let mut result = String::with_capacity(lower.len());
    let mut last_dash = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            result.push(c);
            last_dash = false;
        } else {
            if !last_dash {
                result.push('-');
            }
            last_dash = true;
        }
    }
    // Strip leading/trailing dashes and truncate to 63 chars
    let trimmed = result.trim_matches('-');
    trimmed.chars().take(63).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_project_id() {
        assert_eq!(sanitize_project_id("MyApp_v2"), "myapp-v2");
        assert_eq!(sanitize_project_id("my--app"), "my-app");
        assert_eq!(sanitize_project_id("--leading"), "leading");
        assert_eq!(sanitize_project_id("trailing--"), "trailing");
        assert_eq!(sanitize_project_id("hello world"), "hello-world");
    }
}
