use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::db::models::Project;

use super::super::stats::{ServiceInfo, ServiceVolumeInfo};
use litebin_common::types::{DeployType, ProjectStatus, VolumeMount, scope_volume_source};

// ── Public Stats (service-level data for the public service) ──────────────────
// Reuses ServiceInfo from stats.rs — public_stats is just one service's info.

/// Project response for the API — project metadata + public_stats.
/// The internal `Project` struct (with all DB columns) is used by backend code;
/// this struct is the API-facing shape.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProjectResponse {
    pub id: String,
    pub user_id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub is_background: bool,
    /// True when deployment artifacts are ready for a staged project to start.
    pub is_staged: bool,
    pub node_id: Option<String>,
    /// Node the next deploy will land on and its `uname -m` architecture.
    pub target_node: Option<String>,
    pub target_architecture: Option<String>,
    pub status: String,
    pub last_active_at: Option<i64>,
    pub auto_stop_enabled: bool,
    pub auto_stop_timeout_mins: i64,
    pub auto_start_enabled: bool,
    pub allow_raw_ports: bool,
    pub custom_domain: Option<String>,
    pub service_count: Option<i64>,
    pub service_summary: Option<String>,
    pub deploy_type: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub public_stats: Option<ServiceInfo>,
    /// Waker wrong-port hint; absent when no 502 signal (heuristic, not health).
    pub port_mismatch: Option<PortMismatch>,
    /// True when demo mode is enabled on this project.
    pub demo_mode: bool,
    /// True when the project was created by adopting existing containers
    /// (scan/import) — the "imported" chip.
    pub imported: bool,
    /// An "undo import" is available: adoption markers still match the live
    /// containers and no service was recreated at import.
    pub undoable: bool,
}

/// The port the proxy dials vs the ports the container declares.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PortMismatch {
    pub routed_port: u16,
    pub container_ports: Vec<u16>,
}

/// Build PublicStats for a single-service project (no project_services row).
fn public_stats_from_project(project: &Project) -> Option<ServiceInfo> {
    if project.is_background {
        return None;
    }
    let image = project.image.as_deref()?.to_string();
    if image.is_empty() {
        return None;
    }

    // Parse volumes JSON and convert to ServiceVolumeInfo
    let volumes: Vec<ServiceVolumeInfo> = match &project.volumes {
        Some(json) => serde_json::from_str::<Vec<VolumeMount>>(json)
            .unwrap_or_default()
            .into_iter()
            .map(|v| ServiceVolumeInfo {
                volume_name: v.name.map(|name| scope_volume_source(&name, &project.id)),
                container_path: v.path,
            })
            .collect(),
        None => vec![],
    };

    Some(ServiceInfo {
        service_name: "web".to_string(),
        image,
        port: project.internal_port,
        mapped_port: project.mapped_port,
        is_public: true,
        status: project.status.clone(),
        container_id: project.container_id.clone(),
        cmd: project.cmd.clone(),
        cpu_percent: None,
        memory_usage: None,
        memory_limit_mb: project.memory_limit_mb,
        cpu_limit: project.cpu_limit,
        disk_gb: None,
        data_gb: None,
        ephemeral_gb: None,
        volumes,
        ports: vec![],
    })
}

/// Row shape of the public service read from project_services.
type PublicServiceRow = (
    String,
    String,
    Option<i64>,
    Option<i64>,
    bool,
    ProjectStatus,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<f64>,
);

/// Same row with the owning project id in front (bulk query shape).
type PublicServiceQueryRow = (
    String,
    String,
    String,
    Option<i64>,
    Option<i64>,
    bool,
    ProjectStatus,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<f64>,
);

/// Node facts for target_node / target_architecture resolution.
struct NodeIndex {
    online: HashSet<String>,
    arch: HashMap<String, Option<String>>,
}

/// Facts from the project's import_history row.
struct HistoryRow {
    undone_at: Option<i64>,
    imported_at: i64,
    recreated_services: i64,
}

/// project_volumes rows keyed by (project_id, service_name).
type VolumeMap = HashMap<(String, String), Vec<(Option<String>, String)>>;

/// Per-project lookups loaded in bulk; query failures fall back to empty maps.
struct ResponseContext {
    /// None when the nodes query failed (target_node/arch are None).
    nodes: Option<NodeIndex>,
    demo_ids: HashSet<String>,
    /// Projects with at least one service carrying an adoption marker.
    marker_projects: HashSet<String>,
    /// Projects where every service row is adopted and still on its imported container.
    adopted_live: HashSet<String>,
    history: HashMap<String, HistoryRow>,
    public_services: HashMap<String, PublicServiceRow>,
    volumes: VolumeMap,
}

impl ResponseContext {
    fn empty() -> Self {
        Self {
            nodes: None,
            demo_ids: HashSet::new(),
            marker_projects: HashSet::new(),
            adopted_live: HashSet::new(),
            history: HashMap::new(),
            public_services: HashMap::new(),
            volumes: HashMap::new(),
        }
    }

    async fn load(db: &sqlx::SqlitePool, projects: &[Project]) -> Self {
        if projects.is_empty() {
            return Self::empty();
        }
        let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        let ph = vec!["?"; ids.len()].join(",");

        let nodes_q =
            sqlx::query_as::<_, (String, String, Option<String>)>("SELECT id, status, architecture FROM nodes");
        let mut demo_q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT project_id FROM demo_config WHERE project_id IN ({ph})"
        )));
        let mut svc_q = sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<String>)>(
            sqlx::AssertSqlSafe(format!(
                "SELECT project_id, imported_original_name, imported_container_id, container_id \
                     FROM project_services WHERE project_id IN ({ph})"
            )),
        );
        let mut hist_q = sqlx::query_as::<_, (String, Option<i64>, i64, i64)>(sqlx::AssertSqlSafe(format!(
            "SELECT project_id, undone_at, imported_at, recreated_services \
             FROM import_history WHERE project_id IN ({ph})"
        )));
        let mut pub_q = sqlx::query_as::<_, PublicServiceQueryRow>(sqlx::AssertSqlSafe(format!(
            "SELECT project_id, service_name, image, port, mapped_port, is_public, status, container_id, cmd, \
             memory_limit_mb, cpu_limit FROM project_services WHERE is_public = 1 AND project_id IN ({ph})"
        )));
        let mut vol_q = sqlx::query_as::<_, (String, String, Option<String>, String)>(sqlx::AssertSqlSafe(format!(
            "SELECT project_id, service_name, volume_name, container_path \
                 FROM project_volumes WHERE project_id IN ({ph}) ORDER BY container_path"
        )));
        for id in &ids {
            demo_q = demo_q.bind(*id);
            svc_q = svc_q.bind(*id);
            hist_q = hist_q.bind(*id);
            pub_q = pub_q.bind(*id);
            vol_q = vol_q.bind(*id);
        }

        let (nodes_res, demo_res, svc_res, hist_res, pub_res, vol_res) = tokio::join!(
            nodes_q.fetch_all(db),
            demo_q.fetch_all(db),
            svc_q.fetch_all(db),
            hist_q.fetch_all(db),
            pub_q.fetch_all(db),
            vol_q.fetch_all(db),
        );

        let nodes = nodes_res.ok().map(|rows| {
            let mut online = HashSet::new();
            let mut arch = HashMap::new();
            for (id, status, architecture) in rows {
                if status == "online" {
                    online.insert(id.clone());
                }
                arch.insert(id, architecture);
            }
            NodeIndex { online, arch }
        });

        let mut marker_projects = HashSet::new();
        let mut has_services = HashSet::new();
        let mut disqualified = HashSet::new();
        for (pid, orig_name, orig_cid, cid) in svc_res.unwrap_or_default() {
            has_services.insert(pid.clone());
            if orig_name.is_some() {
                marker_projects.insert(pid.clone());
            }
            let live = orig_name.is_some()
                && orig_cid.is_some()
                && cid.as_deref().is_some_and(|c| !c.is_empty())
                && cid == orig_cid;
            if !live {
                disqualified.insert(pid);
            }
        }
        let adopted_live: HashSet<String> = has_services.difference(&disqualified).cloned().collect();

        let history = hist_res
            .unwrap_or_default()
            .into_iter()
            .map(|(pid, undone_at, imported_at, recreated_services)| {
                (pid, HistoryRow { undone_at, imported_at, recreated_services })
            })
            .collect();

        let mut public_services: HashMap<String, PublicServiceRow> = HashMap::new();
        for (
            pid,
            service_name,
            image,
            port,
            mapped_port,
            is_public,
            status,
            container_id,
            cmd,
            memory_limit_mb,
            cpu_limit,
        ) in pub_res.unwrap_or_default()
        {
            // First row wins (mirrors LIMIT 1).
            public_services.entry(pid).or_insert((
                service_name,
                image,
                port,
                mapped_port,
                is_public,
                status,
                container_id,
                cmd,
                memory_limit_mb,
                cpu_limit,
            ));
        }

        let mut volumes: VolumeMap = HashMap::new();
        for (pid, service_name, volume_name, container_path) in vol_res.unwrap_or_default() {
            volumes.entry((pid, service_name)).or_default().push((volume_name, container_path));
        }

        Self {
            nodes,
            demo_ids: demo_res.unwrap_or_default().into_iter().collect(),
            marker_projects,
            adopted_live,
            history,
            public_services,
            volumes,
        }
    }

    fn build(&self, project: &Project, state: &crate::AppState) -> ProjectResponse {
        // Sticky node while online, else local (select_node_for_sticky, no override).
        let (target_node, target_architecture) = match &self.nodes {
            None => (None, None),
            Some(index) => {
                let target = match project.node_id.as_deref() {
                    Some(id) if index.online.contains(id) => id.to_string(),
                    _ => crate::nodes::selector::LOCAL_NODE.to_string(),
                };
                let arch = index.arch.get(&target).cloned().flatten();
                (Some(target), arch)
            }
        };

        // Provenance marker: adoption markers on the rows, or — for groups whose
        // every service was recreated (their markers are NULL by design) — the
        // import history, scoped to this row's lifetime (history outlives deleted
        // projects, so a later project reusing the id must not inherit the chip).
        let history = self.history.get(&project.id);
        let imported = self.marker_projects.contains(&project.id)
            || history.is_some_and(|h| h.undone_at.is_none() && h.imported_at >= project.created_at);
        // `undoable` mirrors the undo_import guard: every service adopted and
        // still running the exact container it was imported as, nothing recreated.
        let undoable = self.adopted_live.contains(&project.id) && history.is_none_or(|h| h.recreated_services == 0);

        let public_stats = if project.deploy_type == Some(DeployType::Compose) {
            // Multi-service: the public service comes from project_services.
            self.public_services.get(&project.id).map(|row| {
                let (
                    service_name,
                    image,
                    port,
                    mapped_port,
                    is_public,
                    status,
                    container_id,
                    _cmd,
                    memory_limit_mb,
                    cpu_limit,
                ) = row.clone();
                let volumes: Vec<ServiceVolumeInfo> = self
                    .volumes
                    .get(&(project.id.clone(), service_name.clone()))
                    .map(|rows| {
                        rows.iter()
                            .map(|(volume_name, container_path)| ServiceVolumeInfo {
                                volume_name: volume_name.clone(),
                                container_path: container_path.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                ServiceInfo {
                    service_name,
                    image,
                    port,
                    mapped_port,
                    is_public,
                    status,
                    container_id,
                    cmd: None, // multi-service uses compose for commands
                    cpu_percent: None,
                    memory_usage: None,
                    memory_limit_mb,
                    cpu_limit,
                    disk_gb: None,
                    data_gb: None,
                    ephemeral_gb: None,
                    volumes,
                    ports: vec![],
                }
            })
        } else {
            // Single-service: build from project row
            public_stats_from_project(project)
        };

        ProjectResponse {
            id: project.id.clone(),
            user_id: project.user_id.clone(),
            name: project.name.clone(),
            description: project.description.clone(),
            is_background: project.is_background,
            is_staged: crate::routes::manage::helpers::project_is_staged(project),
            node_id: project.node_id.clone(),
            target_node,
            target_architecture,
            status: project.status.to_string(),
            last_active_at: project.last_active_at,
            auto_stop_enabled: project.auto_stop_enabled,
            auto_stop_timeout_mins: project.auto_stop_timeout_mins,
            auto_start_enabled: project.auto_start_enabled,
            allow_raw_ports: project.allow_raw_ports,
            custom_domain: project.custom_domain.clone(),
            service_count: project.service_count,
            service_summary: project.service_summary.clone(),
            deploy_type: project.deploy_type.as_ref().map(|d| d.to_string()),
            created_at: project.created_at,
            updated_at: project.updated_at,
            public_stats,
            port_mismatch: state
                .port_mismatches
                .get(&project.id)
                .map(|entry| PortMismatch { routed_port: entry.0, container_ports: entry.1.clone() }),
            demo_mode: self.demo_ids.contains(&project.id),
            imported,
            undoable,
        }
    }
}

/// Build responses for a set of projects with bulk lookups.
pub(super) async fn to_project_responses(projects: &[Project], state: &crate::AppState) -> Vec<ProjectResponse> {
    if projects.is_empty() {
        return Vec::new();
    }
    let ctx = ResponseContext::load(&state.db, projects).await;
    projects.iter().map(|project| ctx.build(project, state)).collect()
}

/// Build ProjectResponse from a single Project row.
pub(super) async fn to_project_response(project: &Project, state: &crate::AppState) -> ProjectResponse {
    let ctx = ResponseContext::load(&state.db, std::slice::from_ref(project)).await;
    ctx.build(project, state)
}
