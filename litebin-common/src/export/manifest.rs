//! Export manifest — the portable DB shape carried inside an export bundle.
//!
//! Everything import needs to recreate a project on another master: durable
//! `projects` fields (custom domain included), service rows, scoped volumes,
//! routes, and the uploaded images carried in the bundle. Instance-specific
//! fields (user, node, container state, status) are deliberately absent.

use serde::{Deserialize, Serialize};

use crate::types::{DeployType, Project};

pub const MANIFEST_FORMAT: &str = "litebin.export";
/// v4: flat archive — `manifest.json`, flat `project/`, `volumes/` and `images/`
/// trees, and a `manifest.footer.json` with payload hashes.
pub const MANIFEST_VERSION: i64 = 4;
pub const FOOTER_ENTRY: &str = "manifest.footer.json";

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportManifest {
    pub format: String,
    pub version: i64,
    pub created_at: i64,
    pub source: ExportSource,
    pub project: ExportProject,
    pub services: Vec<ExportService>,
    pub volumes: Vec<ExportVolume>,
    /// Uploaded images carried in the bundle (`sha256:` refs only; registry refs pull fresh).
    pub images: Vec<ExportImage>,
    /// Path routes and alias subdomains (claimed on import unless taken).
    #[serde(default)]
    pub routes: Vec<ExportRoute>,
    /// Granted capability ids (docker-observe, host-network, raw-ports).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Per-payload integrity for the directory trees (`project`, volumes).
    #[serde(default)]
    pub payloads: Vec<ExportPayload>,
    pub flags: ExportFlags,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportSource {
    pub master_version: String,
    pub node_id: String,
    pub architecture: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportProject {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub is_background: bool,
    pub image: Option<String>,
    pub internal_port: Option<i64>,
    pub cmd: Option<String>,
    pub memory_limit_mb: Option<i64>,
    pub cpu_limit: Option<f64>,
    pub auto_stop_enabled: bool,
    pub auto_stop_timeout_mins: i64,
    pub auto_start_enabled: bool,
    pub allow_raw_ports: bool,
    pub allow_docker_access: bool,
    /// Raw single-service volume mounts (JSON column) — scoping derives at run time.
    pub volumes: Option<String>,
    /// `"image"` | `"compose"`.
    pub deploy_type: Option<String>,
    /// User-owned custom domain; claimed on import unless another project holds it.
    #[serde(default)]
    pub custom_domain: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportService {
    pub service_name: String,
    pub image: String,
    pub port: Option<i64>,
    pub cmd: Option<String>,
    pub is_public: bool,
    pub depends_on: Option<String>,
    pub memory_limit_mb: Option<i64>,
    pub cpu_limit: Option<f64>,
    pub is_oneshot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportVolume {
    /// Scoped name on the source (`litebin_{id}_{name}` / `projects/{id}/…`).
    pub scoped_name: String,
    pub service_name: String,
    pub container_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportFooter {
    pub format: String,
    pub version: i64,
    /// Per-tree integrity for `project`, `volumes/<slug>` and `images`.
    pub payloads: Vec<ExportPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportImage {
    pub r#ref: String,
    /// Whether this uploaded image's payload is carried in the archive.
    #[serde(default)]
    pub included: bool,
    /// Ordered layer diffIDs (bottom → top) recorded when the image was captured.
    #[serde(default)]
    pub layers: Vec<String>,
    /// OCI manifest blob digest inside the archive's `images/` layout.
    #[serde(default)]
    pub manifest_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportPayload {
    /// Bundle entry name (`project.tar`, `volumes/<scoped>.tar`).
    pub name: String,
    /// `"project"` | `"volume"`.
    pub kind: String,
    /// Directory tree inside the archive staging root when there is one.
    #[serde(default)]
    pub dir: Option<String>,
    /// Canonical content hash of the directory tree.
    pub sha256: String,
    /// Total file bytes in the tree.
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportRoute {
    /// `"path"` | `"alias"`.
    pub route_type: String,
    pub path: Option<String>,
    pub subdomain: Option<String>,
    pub upstream: String,
    pub priority: i64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportFlags {
    pub include_env: bool,
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
}

/// sqlx row shapes for the manifest's tuple queries.
type ServiceRow = (String, String, Option<i64>, Option<String>, bool, Option<String>, Option<i64>, Option<f64>, bool);
pub type RouteRow = (String, Option<String>, Option<String>, String, i64);

/// Image refs a project deploys from: service rows for compose projects,
/// the primary image otherwise.
pub async fn project_image_refs(db: &sqlx::SqlitePool, project: &Project) -> Vec<String> {
    if project.deploy_type == Some(DeployType::Compose) {
        sqlx::query_scalar("SELECT image FROM project_services WHERE project_id = ? AND image IS NOT NULL")
            .bind(&project.id)
            .fetch_all(db)
            .await
            .unwrap_or_default()
    } else {
        project.image.clone().into_iter().collect()
    }
}

/// Build a manifest from the DB rows of a live project.
pub async fn build_from_db(
    db: &sqlx::SqlitePool,
    project: &Project,
    source: ExportSource,
    include_env: bool,
    include_volumes: bool,
    include_images: bool,
) -> anyhow::Result<ExportManifest> {
    let services: Vec<ServiceRow> = sqlx::query_as(
        "SELECT service_name, image, port, cmd, is_public, depends_on, memory_limit_mb, cpu_limit, is_oneshot \
         FROM project_services WHERE project_id = ?",
    )
    .bind(&project.id)
    .fetch_all(db)
    .await?;

    let volumes: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT volume_name, container_path, service_name FROM project_volumes WHERE project_id = ? AND volume_name IS NOT NULL ORDER BY rowid",
    )
    .bind(&project.id)
    .fetch_all(db)
    .await?;

    let capabilities: Vec<(String,)> =
        sqlx::query_as("SELECT capability FROM project_capabilities WHERE project_id = ?")
            .bind(&project.id)
            .fetch_all(db)
            .await
            .unwrap_or_default();
    let capabilities = capabilities.into_iter().map(|(c,)| c).collect();

    let images = project_image_refs(db, project)
        .await
        .into_iter()
        .filter(|r| r.starts_with("sha256:"))
        .map(|r| ExportImage { included: include_images, r#ref: r, layers: Vec::new(), manifest_digest: None })
        .collect();

    let routes: Vec<RouteRow> = sqlx::query_as(
        "SELECT route_type, path, subdomain, upstream, priority FROM project_routes WHERE project_id = ?",
    )
    .bind(&project.id)
    .fetch_all(db)
    .await?;
    let routes = routes
        .into_iter()
        .map(|(route_type, path, subdomain, upstream, priority)| ExportRoute {
            route_type,
            path,
            subdomain,
            upstream,
            priority,
        })
        .collect();

    Ok(ExportManifest {
        format: MANIFEST_FORMAT.to_string(),
        version: MANIFEST_VERSION,
        created_at: chrono::Utc::now().timestamp(),
        source,
        project: ExportProject {
            id: project.id.clone(),
            name: project.name.clone(),
            description: project.description.clone(),
            is_background: project.is_background,
            image: project.image.clone(),
            internal_port: project.internal_port,
            cmd: project.cmd.clone(),
            memory_limit_mb: project.memory_limit_mb,
            cpu_limit: project.cpu_limit,
            auto_stop_enabled: project.auto_stop_enabled,
            auto_stop_timeout_mins: project.auto_stop_timeout_mins,
            auto_start_enabled: project.auto_start_enabled,
            allow_raw_ports: project.allow_raw_ports,
            allow_docker_access: project.allow_docker_access,
            volumes: project.volumes.clone(),
            deploy_type: project.deploy_type.as_ref().map(|d| d.to_string()),
            custom_domain: project.custom_domain.clone(),
        },
        services: services
            .into_iter()
            .map(|(service_name, image, port, cmd, is_public, depends_on, memory_limit_mb, cpu_limit, is_oneshot)| {
                ExportService {
                    service_name,
                    image,
                    port,
                    cmd,
                    is_public,
                    depends_on,
                    memory_limit_mb,
                    cpu_limit,
                    is_oneshot,
                }
            })
            .collect(),
        volumes: volumes
            .into_iter()
            .map(|(scoped_name, container_path, service_name)| ExportVolume {
                scoped_name,
                service_name,
                container_path,
            })
            .collect(),
        images,
        routes,
        capabilities,
        payloads: Vec::new(),
        flags: ExportFlags { include_env, include_volumes, include_images },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_images_round_trip_without_files() {
        let manifest = ExportManifest {
            format: MANIFEST_FORMAT.into(),
            version: MANIFEST_VERSION,
            created_at: 123,
            source: ExportSource { master_version: "0.4.14".into(), node_id: "local".into(), architecture: None },
            project: ExportProject {
                id: "app".into(),
                name: None,
                description: None,
                is_background: false,
                image: Some("sha256:abcdef".into()),
                internal_port: None,
                cmd: None,
                memory_limit_mb: None,
                cpu_limit: None,
                auto_stop_enabled: true,
                auto_stop_timeout_mins: 15,
                auto_start_enabled: false,
                allow_raw_ports: false,
                allow_docker_access: false,
                volumes: None,
                deploy_type: Some("single".into()),
                custom_domain: None,
            },
            services: vec![],
            volumes: vec![],
            images: vec![ExportImage {
                r#ref: "sha256:abcdef".into(),
                included: false,
                layers: vec![],
                manifest_digest: None,
            }],
            routes: vec![],
            capabilities: vec![],
            payloads: vec![],
            flags: ExportFlags { include_env: true, include_volumes: false, include_images: false },
        };
        let back: ExportManifest = serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(back.images[0].r#ref, "sha256:abcdef");
        assert!(!back.images[0].included);
        assert!(!back.flags.include_images);
    }

    #[test]
    fn round_trips_through_json() {
        let manifest = ExportManifest {
            format: MANIFEST_FORMAT.into(),
            version: MANIFEST_VERSION,
            created_at: 123,
            source: ExportSource {
                master_version: "0.4.14".into(),
                node_id: "local".into(),
                architecture: Some("x86_64".into()),
            },
            project: ExportProject {
                id: "my-app".into(),
                name: Some("My App".into()),
                description: None,
                is_background: false,
                image: None,
                internal_port: Some(3000),
                cmd: None,
                memory_limit_mb: None,
                cpu_limit: None,
                auto_stop_enabled: true,
                auto_stop_timeout_mins: 15,
                auto_start_enabled: false,
                allow_raw_ports: false,
                allow_docker_access: false,
                volumes: None,
                deploy_type: Some("compose".into()),
                custom_domain: Some("app.example.com".into()),
            },
            services: vec![ExportService {
                service_name: "web".into(),
                image: "nginx:1.27".into(),
                port: Some(80),
                cmd: None,
                is_public: true,
                depends_on: None,
                memory_limit_mb: None,
                cpu_limit: None,
                is_oneshot: false,
            }],
            volumes: vec![ExportVolume {
                scoped_name: "litebin_my-app_pgdata".into(),
                service_name: "db".into(),
                container_path: Some("/var/lib/postgresql/data".into()),
            }],
            images: vec![ExportImage {
                r#ref: "sha256:abcdef".into(),
                included: true,
                layers: vec!["sha256:aa".into(), "sha256:bb".into()],
                manifest_digest: Some("sha256:cc".into()),
            }],
            capabilities: vec!["docker-observe".into()],
            routes: vec![ExportRoute {
                route_type: "alias".into(),
                path: None,
                subdomain: Some("short".into()),
                upstream: "web:3000".into(),
                priority: 100,
            }],
            payloads: vec![ExportPayload {
                name: "project.tar".into(),
                kind: "project".into(),
                dir: Some("project".into()),
                sha256: "sha256:tree".into(),
                size_bytes: 42,
            }],
            flags: ExportFlags { include_env: true, include_volumes: true, include_images: true },
        };
        let json = serde_json::to_string(&manifest).unwrap();
        let back: ExportManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.project.id, "my-app");
        assert_eq!(back.volumes[0].scoped_name, "litebin_my-app_pgdata");
        assert!(back.images[0].included);
        assert_eq!(back.images[0].layers, vec!["sha256:aa", "sha256:bb"]);
        assert_eq!(back.images[0].manifest_digest.as_deref(), Some("sha256:cc"));
        assert_eq!(back.payloads[0].sha256, "sha256:tree");
        assert_eq!(back.routes[0].subdomain.as_deref(), Some("short"));
        assert_eq!(back.project.custom_domain.as_deref(), Some("app.example.com"));
        assert!(back.flags.include_env);
    }

    #[test]
    fn v2_manifests_parse_without_v3_fields() {
        let v2 = serde_json::json!({
            "format": MANIFEST_FORMAT,
            "version": 2,
            "created_at": 1,
            "source": { "master_version": "0.4.30", "node_id": "local", "architecture": null },
            "project": {
                "id": "app", "name": null, "description": null, "is_background": false,
                "image": null, "internal_port": null, "cmd": null, "memory_limit_mb": null,
                "cpu_limit": null, "auto_stop_enabled": true, "auto_stop_timeout_mins": 15,
                "auto_start_enabled": false, "allow_raw_ports": false, "allow_docker_access": false,
                "volumes": null, "deploy_type": "compose"
            },
            "services": [], "volumes": [],
            "images": [{ "ref": "sha256:abc", "included": false }],
            "flags": { "include_env": true, "include_volumes": true, "include_images": true }
        });
        let back: ExportManifest = serde_json::from_value(v2).unwrap();
        assert!(back.payloads.is_empty());
        assert!(back.images[0].layers.is_empty());
        assert!(back.images[0].manifest_digest.is_none());
    }
}
