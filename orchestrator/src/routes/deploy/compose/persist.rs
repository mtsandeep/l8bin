use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::AppState;
use litebin_common::error::ApiError;
use litebin_common::types::{DeployType, ProjectStatus};

use super::form::ComposeForm;
use super::preflight::{TargetPreflightError, require_live_host_network_target, resolve_target_before_mutation};
use super::validate::ValidatedCompose;

/// State persisted by the deploy, needed by the stage/remote/local phases.
pub(super) struct PersistedCompose {
    pub project: crate::db::models::Project,
    pub docker_observe: bool,
    pub host_network: bool,
    pub target_node_id: String,
    pub old_service_digests: HashMap<String, String>,
    pub existing_node_id: Option<String>,
    pub was_stopped: bool,
}

/// Acquire the deploy lock, resolve + preflight the target node, capture old
/// digests, write compose.yaml, upsert the projects/services/volumes rows,
/// persist grants, and read the project back.
pub(super) async fn persist_compose_deploy(
    state: &AppState,
    user_id: &str,
    form: &ComposeForm,
    v: &mut ValidatedCompose,
    now: i64,
) -> Result<PersistedCompose, ApiError> {
    let project_id = &form.project_id;

    // Validate + canonicalize custom_domain before it reaches the DB or Caddy host matchers.
    let custom_domain = match form.custom_domain.as_deref() {
        None => None,
        Some(d) if d.trim().is_empty() => None,
        Some(d) => Some(crate::validation::validate_custom_domain(d).map_err(ApiError::bad_request)?),
    };

    // Acquire deploy lock
    let semaphore =
        state.project_locks.entry(project_id.clone()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let _permit = semaphore.acquire().await.map_err(|_| ApiError::internal("project deploy lock closed"))?;

    // Re-read the sticky node under the deploy lock so a queued redeploy sees
    // the target selected by the deploy that ran immediately before it.
    let existing_node_id: Option<String> = sqlx::query_scalar("SELECT node_id FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();

    // Resolve the sticky/override/automatic target and validate host-network
    // eligibility before changing project state, grants, artifacts, or stage metadata.
    let requests_host_network = v.compose.services.values().any(|service| service.uses_host_network());
    let preflight_state = state;
    let target_node_id = match resolve_target_before_mutation(
        &state.db,
        existing_node_id.as_deref(),
        form.node_id.clone(),
        requests_host_network,
        |target_node_id| async move { require_live_host_network_target(preflight_state, &target_node_id).await },
    )
    .await
    {
        Ok(id) => id,
        Err(TargetPreflightError::Selection(error)) => {
            return Err(ApiError::service_unavailable(format!("{error:?}")));
        }
        Err(TargetPreflightError::Eligibility(error)) => {
            return Err(ApiError::unprocessable_entity(error.to_string()));
        }
    };

    // Capture old per-service image digests for cleanup after redeploy.
    let old_service_digests = if v.is_update {
        crate::routes::manage::capture_service_digests(state, project_id, existing_node_id.as_deref(), None).await
    } else {
        std::collections::HashMap::new()
    };

    // Ensure project directory exists and write compose.yaml (and optional runtime .env) to disk
    crate::routes::manage::ensure_project_dir_and_env(project_id);
    if let Some(ref env) = form.env {
        crate::routes::env::apply_deploy_env(state, project_id, "local", env).await?;
    }

    let compose_path = std::path::PathBuf::from("projects").join(project_id).join("compose.yaml");
    let existing_yaml = std::fs::read_to_string(&compose_path).ok();
    // On partial redeploy, keep existing images for untouched services so compose.yaml
    // and future starts/wakes never lose them.
    if let Some(ref targets) = v.target_services {
        let target_set: std::collections::HashSet<&str> = targets.iter().map(String::as_str).collect();
        let db_images: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
            "SELECT service_name, image FROM project_services WHERE project_id = ? AND image != ''",
        )
        .bind(project_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
        let (patched_yaml, filled) =
            carry_forward_images(&v.compose_yaml, existing_yaml.as_deref(), &db_images, &target_set);
        if !filled.is_empty() {
            v.compose_yaml = patched_yaml;
            for (svc_name, image) in filled {
                if let Some(svc) = v.compose.services.get_mut(&svc_name) {
                    svc.image = Some(image);
                }
            }
        }
    }
    // Adoption metadata only ever exists in the stored compose (written at
    // import) — redeploys submit the user's own YAML. Carry it forward so
    // adopted volumes are never re-scoped; both the volume rows below and
    // the run-time verbatim-mount decision read the block back from this file.
    if let Some((patched, added)) = carry_forward_adopted_volumes(&v.compose_yaml, existing_yaml.as_deref()) {
        v.compose_yaml = patched;
        v.compose.x_litebin.adopted_volumes.extend(added);
    }
    let compose = &v.compose;
    std::fs::write(&compose_path, &v.compose_yaml)
        .map_err(|e| ApiError::internal(format!("failed to write compose.yaml: {e}")))?;

    // Determine the public service's port for the projects row
    let public_svc = v.public_service.as_deref().map(|name| &compose.services[name]);
    let public_port: Option<i64> = public_svc.and_then(|svc| svc.exposed_ports().first().map(|(p, _)| *p as i64));
    let public_image: Option<String> = public_svc.and_then(|svc| svc.image.clone());

    // Build service_count and service_summary
    let service_count = compose.services.len() as i64;
    let service_summary = v.start_order.join(":");

    // Capture prior stopped state before upsert so stopped partial redeploys transition to 'deploying'.
    let was_stopped = if v.target_services.is_some() && v.is_update {
        sqlx::query_scalar::<_, String>("SELECT status FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .is_some_and(|s| s == "stopped")
    } else {
        false
    };

    // Keep running projects 'running' on partial redeploy; transition stopped ones to 'deploying'.
    let project_status = if v.stage_only {
        ProjectStatus::Pending
    } else if v.target_services.is_some() && !was_stopped {
        ProjectStatus::Running
    } else {
        ProjectStatus::Deploying
    };

    // On redeploy, preserve existing raw-port access unless explicitly provided.
    let db_allow_raw_ports = if v.is_update && form.allow_raw_ports.is_none() {
        let existing = match sqlx::query_scalar::<_, bool>("SELECT allow_raw_ports FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.db)
            .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!(project_id = %project_id, error = %e, "compose deploy: failed to read allow_raw_ports, using defaults");
                None
            }
        };
        existing.or(form.allow_raw_ports)
    } else {
        form.allow_raw_ports
    };

    let allow_raw_ports = db_allow_raw_ports.unwrap_or(false);

    // Upsert project row
    let result = sqlx::query(
        r#"
        INSERT INTO projects (id, user_id, name, description, is_background, image, internal_port, status, auto_stop_enabled, auto_stop_timeout_mins, auto_start_enabled, custom_domain, allow_raw_ports, allow_docker_access, memory_limit_mb, cpu_limit, service_count, service_summary, deploy_type, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(id) DO UPDATE SET
            user_id = excluded.user_id,
            is_background = excluded.is_background,
            image = excluded.image,
            internal_port = excluded.internal_port,
            container_id = CASE WHEN excluded.is_background = 1 THEN NULL ELSE projects.container_id END,
            mapped_port = CASE WHEN excluded.is_background = 1 THEN NULL ELSE projects.mapped_port END,
            status = CASE WHEN excluded.status = 'running' THEN projects.status ELSE excluded.status END,
            name = CASE WHEN excluded.name IS NOT NULL THEN excluded.name ELSE COALESCE(projects.name, excluded.name) END,
            description = CASE WHEN excluded.description IS NOT NULL THEN excluded.description ELSE COALESCE(projects.description, excluded.description) END,
            auto_stop_enabled = excluded.auto_stop_enabled,
            auto_stop_timeout_mins = excluded.auto_stop_timeout_mins,
            auto_start_enabled = excluded.auto_start_enabled,
            custom_domain = CASE WHEN excluded.custom_domain IS NOT NULL THEN excluded.custom_domain ELSE COALESCE(projects.custom_domain, excluded.custom_domain) END,
            allow_raw_ports = excluded.allow_raw_ports,
            allow_docker_access = excluded.allow_docker_access,
            memory_limit_mb = CASE WHEN excluded.memory_limit_mb IS NOT NULL THEN excluded.memory_limit_mb ELSE projects.memory_limit_mb END,
            cpu_limit = CASE WHEN excluded.cpu_limit IS NOT NULL THEN excluded.cpu_limit ELSE projects.cpu_limit END,
            service_count = excluded.service_count,
            service_summary = excluded.service_summary,
            deploy_type = excluded.deploy_type,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(project_id)
    .bind(user_id)
    .bind(&form.name)
    .bind(&form.description)
    .bind(v.is_background)
    .bind(&public_image)
    .bind(public_port)
    .bind(project_status)
    .bind(v.auto_stop)
    .bind(v.auto_stop_mins)
    .bind(v.auto_start)
    .bind(&custom_domain)
    .bind(allow_raw_ports)
    .bind(false)
    .bind(form.memory_limit_mb)
    .bind(form.cpu_limit)
    .bind(service_count)
    .bind(&service_summary)
    .bind(DeployType::Compose)
    .bind(now)
    .bind(now)
    .execute(&state.db)
    .await;

    if let Err(e) = result {
        if crate::validation::is_unique_constraint(&e) {
            return Err(ApiError::conflict(format!("project '{}' already exists", project_id)));
        }
        return Err(e.into());
    }

    // Persist any newly approved capabilities (syncs legacy allow_* columns).
    crate::capabilities::grant_many(&state.db, project_id, &v.pending_grants, Some(user_id))
        .await
        .map_err(|e| ApiError::internal(format!("failed to grant capabilities: {e}")))?;

    // Read project back from DB
    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_one(&state.db)
        .await?;
    let docker_observe = crate::capabilities::has_capability(
        &state.db,
        project_id,
        litebin_common::capabilities::ProjectCapability::DockerObserve,
    )
    .await
    .map_err(|e| ApiError::internal(format!("failed to read docker-observe grant: {e}")))?;
    let host_network = crate::capabilities::has_capability(
        &state.db,
        project_id,
        litebin_common::capabilities::ProjectCapability::HostNetwork,
    )
    .await
    .map_err(|e| ApiError::internal(format!("failed to read host-network grant: {e}")))?;

    // Seed project_services rows for each service in the compose file
    let target_set: Option<std::collections::HashSet<String>> =
        v.target_services.as_ref().map(|ts| ts.iter().cloned().collect());
    let oneshot_names = compose.oneshot_service_names();
    for svc_name in &v.start_order {
        let svc = &compose.services[svc_name];
        let image = svc.image.clone().unwrap_or_default();
        let port: Option<i64> = svc
            .ports
            .as_ref()
            .and_then(|p| p.first())
            .and_then(|spec| litebin_common::compose_run::container_port(spec))
            .map(|p: u16| p as i64);
        let is_public = !v.is_background && v.public_service.as_deref() == Some(svc_name.as_str());
        let is_oneshot = oneshot_names.contains(svc_name);
        let depends_on = svc.depends_on.as_ref().and_then(|d| serde_json::to_string(d).ok());
        let compose_mem: Option<i64> = svc.memory_bytes().map(|bytes| (bytes / (1024 * 1024)) as i64);
        let compose_cpu: Option<f64> =
            svc.cpus.as_ref().and_then(|val| val.as_f64().or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok())));

        // On redeploy, preserve dashboard overrides; otherwise let compose.yaml win
        // (falling back to project-level deploy limits or existing DB values).
        let existing_override: Option<(Option<i64>, Option<f64>, bool)> = sqlx::query_as(
            "SELECT memory_limit_mb, cpu_limit, limits_overridden FROM project_services WHERE project_id = ? AND service_name = ?",
        )
        .bind(project_id)
        .bind(svc_name)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
        let (memory_limit_mb, cpu_limit, limits_overridden) = match existing_override {
            Some((m, c, true)) => (m, c, true),
            Some((m, c, false)) => {
                (compose_mem.or(form.memory_limit_mb).or(m), compose_cpu.or(form.cpu_limit).or(c), false)
            }
            None => (compose_mem.or(form.memory_limit_mb), compose_cpu.or(form.cpu_limit), false),
        };

        // Preserve runtime columns and status for untouched services on partial redeploy.
        let is_targeted = target_set.as_ref().is_none_or(|ts| ts.contains(svc_name));
        let svc_status = if v.stage_only {
            ProjectStatus::Pending
        } else if is_targeted {
            ProjectStatus::Deploying
        } else {
            ProjectStatus::Running
        };
        if let Err(e) = upsert_project_service(
            &state.db,
            project_id,
            svc_name,
            &image,
            port,
            is_public,
            depends_on.as_deref(),
            memory_limit_mb,
            cpu_limit,
            limits_overridden,
            svc_status,
            is_oneshot,
            v.stage_only || is_targeted,
        )
        .await
        {
            tracing::warn!(project_id = %project_id, service = %svc_name, error = %e, "compose deploy: failed to upsert project_services row");
        }
    }

    // Seed project_volumes rows from compose volume definitions
    if let Err(e) =
        sqlx::query("DELETE FROM project_volumes WHERE project_id = ?").bind(project_id).execute(&state.db).await
    {
        tracing::warn!(project_id = %project_id, error = %e, "compose deploy: failed to delete existing volumes");
    }
    // Adopted volumes (x-litebin.adopted-volumes) record verbatim — they mount
    // as-is at run time and project delete must never remove them.
    let adopted_volumes = compose.adopted_volume_names();
    for svc_name in &v.start_order {
        let svc = &compose.services[svc_name];
        if let Some(ref vols) = svc.volumes {
            for vol_str in vols {
                // Parse "source:target[:mode]" format
                let parts: Vec<&str> = vol_str.splitn(3, ':').collect();
                if parts.len() >= 2 {
                    let volume_name = if !parts[0].is_empty() {
                        Some(if adopted_volumes.contains(parts[0]) {
                            parts[0].to_string()
                        } else {
                            litebin_common::types::scope_volume_source(parts[0], project_id)
                        })
                    } else {
                        None
                    };
                    let container_path = parts[1].to_string();
                    if let Err(e) = sqlx::query(
                        "INSERT OR IGNORE INTO project_volumes (project_id, service_name, volume_name, container_path)
                         VALUES (?, ?, ?, ?)",
                    )
                    .bind(project_id)
                    .bind(svc_name)
                    .bind(&volume_name)
                    .bind(&container_path)
                    .execute(&state.db)
                    .await
                    {
                        tracing::warn!(project_id = %project_id, service = %svc_name, error = %e, "compose deploy: failed to insert volume row");
                    }
                }
            }
        }
    }

    // Persist sticky node selection even for staged first deploys.
    if let Err(e) = sqlx::query("UPDATE projects SET node_id = ?, updated_at = ? WHERE id = ?")
        .bind(&target_node_id)
        .bind(now)
        .bind(project_id)
        .execute(&state.db)
        .await
    {
        tracing::warn!(project_id = %project_id, error = %e, "compose deploy: failed to persist node_id");
    }

    Ok(PersistedCompose {
        project,
        docker_observe,
        host_network,
        target_node_id,
        old_service_digests,
        existing_node_id,
        was_stopped,
    })
}

/// Remove service rows for services no longer present in the deployed compose.
/// Called after a full deploy succeeds; partial and staged deploys skip it.
pub(super) async fn remove_stale_services(db: &sqlx::SqlitePool, project_id: &str, keep: &[String]) {
    let existing: Vec<String> = match sqlx::query_scalar(
        "SELECT service_name FROM project_services WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_all(db)
    .await
    {
        Ok(names) => names,
        Err(e) => {
            tracing::warn!(project_id = %project_id, error = %e, "compose deploy: failed to list services for cleanup");
            return;
        }
    };
    for name in existing {
        if keep.iter().any(|kept| kept == &name) {
            continue;
        }
        if let Err(e) = sqlx::query("DELETE FROM project_services WHERE project_id = ? AND service_name = ?")
            .bind(project_id)
            .bind(&name)
            .execute(db)
            .await
        {
            tracing::warn!(project_id = %project_id, service = %name, error = %e, "compose deploy: failed to remove stale service row");
        }
    }
}

/// Upsert a `project_services` row while preserving runtime columns (and `status` when `!update_status`).
#[allow(clippy::too_many_arguments)]
async fn upsert_project_service(
    db: &sqlx::SqlitePool,
    project_id: &str,
    service_name: &str,
    image: &str,
    port: Option<i64>,
    is_public: bool,
    depends_on: Option<&str>,
    memory_limit_mb: Option<i64>,
    cpu_limit: Option<f64>,
    limits_overridden: bool,
    status: ProjectStatus,
    is_oneshot: bool,
    update_status: bool,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO project_services (project_id, service_name, image, port, is_public, depends_on, memory_limit_mb, cpu_limit, limits_overridden, status, is_oneshot)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_id, service_name) DO UPDATE SET
             image             = excluded.image,
             port              = excluded.port,
             is_public         = excluded.is_public,
             depends_on        = excluded.depends_on,
             memory_limit_mb   = excluded.memory_limit_mb,
             cpu_limit         = excluded.cpu_limit,
             limits_overridden = excluded.limits_overridden,
             status            = CASE WHEN ? THEN excluded.status ELSE project_services.status END,
             is_oneshot        = excluded.is_oneshot",
    )
    .bind(project_id)
    .bind(service_name)
    .bind(image)
    .bind(port)
    .bind(is_public)
    .bind(depends_on)
    .bind(memory_limit_mb)
    .bind(cpu_limit)
    .bind(limits_overridden)
    .bind(status)
    .bind(is_oneshot)
    .bind(update_status)
    .execute(db)
    .await
}

/// Fill missing `image:` fields for non-targeted services during a partial redeploy
/// from the previous `compose.yaml` (falling back to `db_images`).
fn carry_forward_images(
    incoming_yaml: &str,
    existing_yaml: Option<&str>,
    db_images: &HashMap<String, String>,
    targets: &std::collections::HashSet<&str>,
) -> (String, HashMap<String, String>) {
    let mut filled = HashMap::new();
    let Ok(mut doc) = serde_yaml::from_str::<serde_yaml::Value>(incoming_yaml) else {
        return (incoming_yaml.to_string(), filled);
    };
    let existing_doc = existing_yaml.and_then(|y| serde_yaml::from_str::<serde_yaml::Value>(y).ok());
    let existing_services = existing_doc.as_ref().and_then(|d| d.get("services")).and_then(|s| s.as_mapping());

    let Some(services) = doc.get_mut("services").and_then(|s| s.as_mapping_mut()) else {
        return (incoming_yaml.to_string(), filled);
    };

    let image_key = serde_yaml::Value::String("image".into());
    let build_key = serde_yaml::Value::String("build".into());
    for (k, v) in services.iter_mut() {
        let Some(svc_name) = k.as_str() else { continue };
        if targets.contains(svc_name) {
            continue;
        }
        let Some(svc_map) = v.as_mapping_mut() else { continue };
        let has_image = svc_map.get(&image_key).and_then(|i| i.as_str()).is_some_and(|s| !s.is_empty());
        if has_image {
            continue;
        }
        let prev_image = existing_services
            .and_then(|m| m.get(k))
            .and_then(|s| s.get(&image_key))
            .and_then(|i| i.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| db_images.get(svc_name).filter(|s| !s.is_empty()).cloned());
        if let Some(img) = prev_image {
            svc_map.remove(&build_key);
            svc_map.insert(image_key.clone(), serde_yaml::Value::String(img.clone()));
            filled.insert(svc_name.to_string(), img);
        }
    }

    if filled.is_empty() {
        (incoming_yaml.to_string(), filled)
    } else {
        (serde_yaml::to_string(&doc).unwrap_or_else(|_| incoming_yaml.to_string()), filled)
    }
}

/// Merge `x-litebin.adopted-volumes` from the previously stored compose into
/// an incoming redeploy. Returns the patched YAML plus the names that were
/// missing from the incoming doc; an empty/absent stored block is a no-op
/// (`None`).
///
/// Union, not intersection: a volume temporarily removed from the compose
/// must stay adopted when it is re-added — never silently re-scoped. Stale
/// names are harmless: they only exempt matching volume sources from scoping,
/// and project delete never removes them either way.
fn carry_forward_adopted_volumes(incoming_yaml: &str, existing_yaml: Option<&str>) -> Option<(String, Vec<String>)> {
    let existing_doc = existing_yaml.and_then(|y| serde_yaml::from_str::<serde_yaml::Value>(y).ok());
    let stored: Vec<String> = existing_doc
        .as_ref()
        .and_then(|d| d.get("x-litebin"))
        .and_then(|x| x.get("adopted-volumes"))
        .and_then(|v| v.as_sequence())
        .map(|seq| seq.iter().filter_map(|n| n.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect())
        .unwrap_or_default();
    if stored.is_empty() {
        return None;
    }

    let mut doc = serde_yaml::from_str::<serde_yaml::Value>(incoming_yaml).ok()?;
    let present: std::collections::HashSet<&str> = doc
        .get("x-litebin")
        .and_then(|x| x.get("adopted-volumes"))
        .and_then(|v| v.as_sequence())
        .map(|seq| seq.iter().filter_map(|n| n.as_str()).collect())
        .unwrap_or_default();
    let missing: Vec<String> = stored.iter().filter(|name| !present.contains(name.as_str())).cloned().collect();
    if missing.is_empty() {
        return None;
    }

    // Merge into the incoming doc's `x-litebin` mapping (created if absent) —
    // same merge-not-replace semantics as the import writer.
    let root = doc.as_mapping_mut()?;
    let x_key = serde_yaml::Value::String("x-litebin".into());
    if !root.contains_key(&x_key) {
        root.insert(x_key.clone(), serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    }
    let x_map = root.get_mut(&x_key).and_then(|x| x.as_mapping_mut())?;
    let vols_key = serde_yaml::Value::String("adopted-volumes".into());
    if !x_map.contains_key(&vols_key) {
        x_map.insert(vols_key.clone(), serde_yaml::Value::Sequence(Vec::new()));
    }
    let vols = x_map.get_mut(&vols_key).and_then(|v| v.as_sequence_mut())?;
    for name in &missing {
        vols.push(serde_yaml::Value::String(name.clone()));
    }

    serde_yaml::to_string(&doc).ok().map(|patched| (patched, missing))
}

#[cfg(test)]
mod tests {
    use super::{
        HashMap, ProjectStatus, carry_forward_adopted_volumes, carry_forward_images, remove_stale_services,
        upsert_project_service,
    };

    #[test]
    fn partial_redeploy_carries_forward_missing_images() {
        let incoming = r#"
services:
  backend:
    build: ./backend
  worker:
    build: ./worker
  frontend:
    image: sha256:new-frontend
"#;
        let existing = r#"
services:
  backend:
    image: sha256:old-backend
  frontend:
    image: sha256:old-frontend
"#;
        let mut db_images = HashMap::new();
        db_images.insert("worker".to_string(), "sha256:db-worker".to_string());
        let targets = std::collections::HashSet::from(["frontend"]);

        let (patched, filled) = carry_forward_images(incoming, Some(existing), &db_images, &targets);
        assert_eq!(filled.get("backend").map(String::as_str), Some("sha256:old-backend"));
        assert_eq!(filled.get("worker").map(String::as_str), Some("sha256:db-worker"));
        assert!(!filled.contains_key("frontend"));

        let parsed: serde_yaml::Value = serde_yaml::from_str(&patched).unwrap();
        assert_eq!(parsed["services"]["backend"]["image"].as_str(), Some("sha256:old-backend"));
        assert!(parsed["services"]["backend"].get("build").is_none());
        assert_eq!(parsed["services"]["worker"]["image"].as_str(), Some("sha256:db-worker"));
        assert_eq!(parsed["services"]["frontend"]["image"].as_str(), Some("sha256:new-frontend"));
    }

    #[test]
    fn full_redeploy_carries_forward_adopted_volumes() {
        // What the user submits from their repo / the dashboard paste box:
        // adoption metadata is never present.
        let incoming = r#"
services:
  web:
    image: nginx:alpine
    volumes:
      - pgdata:/var/lib/postgresql/data
"#;
        // What the import previously stored.
        let existing = r#"
services:
  web:
    image: nginx:alpine
    volumes:
      - pgdata:/var/lib/postgresql/data
x-litebin:
  adopted-volumes:
    - demo-multi_pgdata
"#;

        let (patched, added) = carry_forward_adopted_volumes(incoming, Some(existing)).expect("block merged");
        assert_eq!(added, vec!["demo-multi_pgdata".to_string()]);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&patched).unwrap();
        let names: Vec<&str> =
            parsed["x-litebin"]["adopted-volumes"].as_sequence().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
        assert_eq!(names, vec!["demo-multi_pgdata"]);
        // The submitted services round-trip untouched.
        assert_eq!(parsed["services"]["web"]["image"].as_str(), Some("nginx:alpine"));
    }

    #[test]
    fn adopted_volumes_merge_into_an_existing_x_litebin_block() {
        let incoming = r#"
services:
  web:
    image: nginx:alpine
x-litebin:
  adopted-volumes:
    - kept-from-incoming
"#;
        let existing = r#"
services:
  web:
    image: nginx:alpine
x-litebin:
  adopted-volumes:
    - kept-from-incoming
    - carried-from-stored
"#;

        let (patched, added) = carry_forward_adopted_volumes(incoming, Some(existing)).expect("merged");
        assert_eq!(added, vec!["carried-from-stored".to_string()]);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&patched).unwrap();
        let names: Vec<&str> =
            parsed["x-litebin"]["adopted-volumes"].as_sequence().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
        assert!(names.contains(&"kept-from-incoming"));
        assert!(names.contains(&"carried-from-stored"));
    }

    #[test]
    fn adopted_volumes_carry_is_a_noop_without_a_stored_block() {
        let incoming = "services:\n  web:\n    image: nginx:alpine\n";
        // No stored compose at all (first deploy).
        assert!(carry_forward_adopted_volumes(incoming, None).is_none());
        // Stored compose without the block.
        let existing = "services:\n  web:\n    image: nginx:alpine\n";
        assert!(carry_forward_adopted_volumes(incoming, Some(existing)).is_none());
        // Incoming already carries every stored name.
        let with_block = "services:\n  web:\n    image: nginx:alpine\nx-litebin:\n  adopted-volumes:\n    - v\n";
        assert!(carry_forward_adopted_volumes(with_block, Some(with_block)).is_none());
    }

    #[tokio::test]
    async fn partial_redeploy_preserves_runtime_columns_and_status() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE project_services (
                project_id TEXT NOT NULL,
                service_name TEXT NOT NULL,
                image TEXT NOT NULL,
                port INTEGER,
                cmd TEXT,
                is_public INTEGER NOT NULL DEFAULT 0,
                depends_on TEXT,
                container_id TEXT,
                mapped_port INTEGER,
                memory_limit_mb INTEGER,
                cpu_limit REAL,
                limits_overridden INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'stopped',
                instance_id TEXT,
                is_oneshot INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(project_id, service_name)
            )",
        )
        .execute(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO project_services (project_id, service_name, image, container_id, mapped_port, status)
             VALUES ('demo', 'backend', 'old-backend', 'cid-backend', 8080, 'running'),
                    ('demo', 'frontend', 'old-frontend', 'cid-frontend', 32789, 'running')",
        )
        .execute(&db)
        .await
        .unwrap();

        // Non-targeted service: update_status = false
        upsert_project_service(
            &db,
            "demo",
            "backend",
            "old-backend",
            Some(8080),
            false,
            None,
            None,
            None,
            false,
            ProjectStatus::Running,
            false,
            false,
        )
        .await
        .unwrap();
        // Targeted service: update_status = true
        upsert_project_service(
            &db,
            "demo",
            "frontend",
            "new-frontend",
            Some(3000),
            true,
            None,
            None,
            None,
            false,
            ProjectStatus::Deploying,
            false,
            true,
        )
        .await
        .unwrap();

        let (backend_cid, backend_port, backend_status): (Option<String>, Option<i64>, String) = sqlx::query_as(
            "SELECT container_id, mapped_port, status FROM project_services WHERE project_id = 'demo' AND service_name = 'backend'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(backend_cid.as_deref(), Some("cid-backend"));
        assert_eq!(backend_port, Some(8080));
        assert_eq!(backend_status, "running");

        let (frontend_image, frontend_status): (String, String) = sqlx::query_as(
            "SELECT image, status FROM project_services WHERE project_id = 'demo' AND service_name = 'frontend'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(frontend_image, "new-frontend");
        assert_eq!(frontend_status, "deploying");
    }

    #[tokio::test]
    async fn removes_services_missing_from_compose() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE project_services (project_id TEXT, service_name TEXT, PRIMARY KEY(project_id, service_name))",
        )
        .execute(&db)
        .await
        .unwrap();
        for name in ["exporter", "manager", "zerobyte"] {
            sqlx::query("INSERT INTO project_services (project_id, service_name) VALUES ('backup', ?)")
                .bind(name)
                .execute(&db)
                .await
                .unwrap();
        }
        remove_stale_services(&db, "backup", &["manager".to_string(), "zerobyte".to_string()]).await;
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT service_name FROM project_services WHERE project_id = 'backup' ORDER BY service_name",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(names, vec!["manager", "zerobyte"]);
    }
}
