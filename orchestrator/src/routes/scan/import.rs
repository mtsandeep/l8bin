use litebin_common::types::{DeployType, ProjectStatus, container_name, project_network_name};

use crate::{
    AppState, nodes,
    routes::manage::{StartServicesOpts, ensure_project_dir_and_env, get_node_from_db, start_services},
    status,
};

use super::ImportGroupRequest;
use super::ImportedGroup;
use super::compose_transform::{reconstruct_compose_yaml, resolve_compose_yaml};

/// Parse capability ids from an import request ("raw-ports", "host-network", …).
/// The rule lives in litebin-common, shared with the deploy paths.
pub(super) fn parse_capabilities(
    ids: Option<&[String]>,
) -> Result<Vec<litebin_common::capabilities::ProjectCapability>, String> {
    litebin_common::capabilities::parse_capability_ids(ids.unwrap_or_default())
}

pub(super) async fn import_single_group(
    state: &AppState,
    user_id: &str,
    group: ImportGroupRequest,
) -> Result<(ImportedGroup, bool), String> {
    let project_id = &group.project_id;
    let now = chrono::Utc::now().timestamp();

    if !crate::validation::is_valid_project_id(project_id) {
        return Err(format!(
            "invalid project id '{project_id}': lowercase letters, digits and hyphens only (max 63 chars)"
        ));
    }

    let mut seen_services = std::collections::HashSet::new();
    for c in &group.containers {
        if !seen_services.insert(c.service_name.as_str()) {
            return Err(format!("duplicate service name '{}' in import request", c.service_name));
        }
    }

    // Services that cannot be adopted in place (e.g. Docker socket mounts) —
    // importable only with consent to stop + recreate them sanitized.
    let flagged: Vec<&litebin_common::scan::ScanContainer> =
        group.containers.iter().filter(|c| !c.recreate_reasons.is_empty()).collect();
    let allow_recreate = group.allow_recreate.unwrap_or(false);
    if !flagged.is_empty() && !allow_recreate {
        let names = flagged.iter().map(|c| c.service_name.as_str()).collect::<Vec<_>>().join(", ");
        let reasons = flagged
            .iter()
            .flat_map(|c| c.recreate_reasons.iter().cloned())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "cannot adopt service(s) {names} in place: {reasons}. \
             Pass allow_recreate to stop & recreate them sanitized (they restart; granted docker-observe), \
             or redeploy from sanitized Compose instead"
        ));
    }
    let recreate_services: Vec<String> = flagged.iter().map(|c| c.service_name.clone()).collect();
    let mut capabilities = parse_capabilities(group.capabilities.as_deref())?;

    // Validate project ID doesn't already exist
    let exists: bool = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_one(&state.db)
        .await
        .map(|n: i64| n > 0)
        .unwrap_or(false);
    if exists {
        return Err(format!("project '{}' already exists", project_id));
    }

    // Resolve the remote agent before any DB row is written — a bad/offline
    // node must fail the import with nothing left behind.
    let remote_agent = if group.node_id == "local" {
        None
    } else {
        Some(
            nodes::client::AgentClient::resolve(state, &group.node_id)
                .await
                .map_err(|e| format!("no client for node {}: {e}", group.node_id))?,
        )
    };

    // A group with no exposed ports has nothing to route to — import it as a
    // background project (no subdomain, no auto-stop). Host-network containers
    // are always background: they listen directly on the host, and the compat
    // layer requires host projects to be background.
    let is_background = !group.containers.iter().any(|c| !c.ports.is_empty())
        || group.containers.iter().any(|c| c.network_mode.as_deref() == Some("host"));

    // Determine primary image + port from the public service container
    let public_container = if is_background {
        None
    } else {
        group
            .containers
            .iter()
            .find(|c| group.public_service.as_deref() == Some(&c.service_name))
            .or_else(|| group.containers.iter().find(|c| c.suggested_public))
            .or_else(|| group.containers.iter().find(|c| !c.ports.is_empty()))
    };

    let primary_image = public_container
        .map(|c| c.image.clone())
        .or_else(|| group.containers.first().map(|c| c.image.clone()))
        .unwrap_or_default();
    let primary_port: Option<i64> =
        if is_background { None } else { public_container.and_then(|c| c.ports.first()).map(|p| p.internal as i64) };

    let service_count = group.containers.len() as i64;
    let service_summary = group.containers.iter().map(|c| c.service_name.clone()).collect::<Vec<_>>().join(",");

    // A standalone container is imported as a reconstructed Compose project —
    // the generated compose.yaml carries its image/command/entrypoint/env/ports/volumes
    // so recreates keep them (and adopted volumes keep their names).
    let convert_to_compose = matches!(group.deploy_type, DeployType::Image);

    let env_targets: Vec<&litebin_common::scan::ScanContainer> =
        if convert_to_compose { group.containers.iter().collect() } else { flagged.clone() };
    let env_map = capture_service_envs(state, &group.node_id, &env_targets).await;
    let (compose_yaml, env_content, mut warnings) = resolve_group_compose(
        state,
        &group.node_id,
        group.compose_file_found && !convert_to_compose,
        group.compose_working_dir.as_deref(),
        &group.containers,
        &env_map,
    )
    .await;
    let stored_deploy_type = if convert_to_compose { DeployType::Compose } else { group.deploy_type.clone() };
    for c in &group.containers {
        if c.image_is_local {
            warnings.push(format!("image '{}' is locally built and can't be re-pulled on redeploy", c.image));
        }
    }
    // Compose-derived service columns — same as compose deploy persist.
    let compose_services = compose_bollard::ComposeParser::parse(&compose_yaml).map(|c| c.services).unwrap_or_default();

    // A host-network service is refused at every recreate/start gate without
    // the capability — reject the import up front, with the fix at hand, and
    // preflight the node like a host-network deploy does.
    if compose_services.values().any(|svc| svc.uses_host_network()) {
        if !capabilities.contains(&litebin_common::capabilities::ProjectCapability::HostNetwork) {
            return Err(
                "this group's compose uses host networking — enable the Host networking capability on the review screen and import again"
                    .to_string(),
            );
        }
        crate::routes::deploy::compose::preflight::require_live_host_network_target(state, &group.node_id)
            .await
            .map_err(|e| format!("host networking unavailable on node '{}': {e}", group.node_id))?;
    }

    // ── 2. Write DB rows ────────────────────────────────────────────────────
    let node_id_for_db = if group.node_id == "local" { None::<String> } else { Some(group.node_id.clone()) };
    let auto_stop_enabled = !is_background && group.auto_stop.unwrap_or(true);

    let mut tx = state.db.begin().await.map_err(|e| format!("db begin: {e}"))?;
    sqlx::query(
        "INSERT INTO projects (id, user_id, image, internal_port, status, node_id, \
         service_count, service_summary, deploy_type, name, description, allow_docker_access, \
         last_active_at, auto_stop_enabled, auto_stop_timeout_mins, auto_start_enabled, is_background, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(user_id)
    .bind(&primary_image)
    .bind(primary_port)
    .bind(ProjectStatus::Importing.to_string())
    .bind(&node_id_for_db)
    .bind(service_count)
    .bind(&service_summary)
    .bind(stored_deploy_type.to_string())
    .bind(&group.name)
    .bind(&group.description)
    .bind(0_i64)
    // Anchor the idle clock at creation so the janitor never sees a NULL.
    .bind(now)
    .bind(auto_stop_enabled as i64)
    .bind(state.config.default_auto_stop_mins)
    .bind(!is_background as i64)
    .bind(is_background as i64)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("db insert projects: {e}"))?;

    for container in &group.containers {
        let is_public = !is_background
            && (convert_to_compose
                || group.public_service.as_deref() == Some(&container.service_name)
                || (group.public_service.is_none() && container.suggested_public));
        let port: Option<i64> = container.ports.first().map(|p| p.internal as i64);
        let recreated = !container.recreate_reasons.is_empty();
        let depends_on: Option<String> = compose_services
            .get(&container.service_name)
            .and_then(|svc| svc.depends_on.as_ref())
            .and_then(|d| serde_json::to_string(d).ok());

        sqlx::query(
            "INSERT INTO project_services \
             (project_id, service_name, image, port, is_public, status, container_id, \
              imported_original_name, imported_container_id, depends_on) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(&container.service_name)
        .bind(&container.image)
        .bind(port)
        .bind(is_public as i64)
        // Recreated services start from scratch (their original is removed below).
        .bind(if recreated { ProjectStatus::Stopped.to_string() } else { ProjectStatus::Running.to_string() })
        .bind(&container.container_id)
        // Recorded so the import can be undone by renaming back; undo is
        // valid only while container_id still matches the adopted container.
        // Recreated services were never adopted — no undo markers for them.
        .bind(if recreated { None } else { Some(&container.original_name) })
        .bind(if recreated { None } else { Some(&container.container_id) })
        .bind(&depends_on)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db insert project_services: {e}"))?;

        for vol in &container.volumes {
            sqlx::query(
                "INSERT OR IGNORE INTO project_volumes \
                 (project_id, service_name, volume_name, container_path) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(project_id)
            .bind(&container.service_name)
            .bind(&vol.source)
            .bind(&vol.destination)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("db insert project_volumes: {e}"))?;
        }
    }
    tx.commit().await.map_err(|e| format!("db commit import rows: {e}"))?;

    // Grant requested capabilities (+ docker-observe for recreate consent)
    // before any Docker work: a failed grant must abort before an original
    // container is stopped or removed.
    if !recreate_services.is_empty()
        && !capabilities.contains(&litebin_common::capabilities::ProjectCapability::DockerObserve)
    {
        capabilities.push(litebin_common::capabilities::ProjectCapability::DockerObserve);
    }
    if !capabilities.is_empty()
        && let Err(e) = crate::capabilities::grant_many(&state.db, project_id, &capabilities, Some(user_id)).await
    {
        let _ = sqlx::query("DELETE FROM projects WHERE id = ?").bind(project_id).execute(&state.db).await;
        return Err(format!("grant capabilities: {e}"));
    }

    // ── 3. Build agent import inputs ────────────────────────────────────────
    let network_name = project_network_name(project_id, None);
    let container_specs: Vec<litebin_common::agent_api::ContainerImportSpec> = group
        .containers
        .iter()
        .map(|c| litebin_common::agent_api::ContainerImportSpec {
            container_id: c.container_id.clone(),
            new_name: container_name(project_id, &c.service_name, None),
            service_name: c.service_name.clone(),
        })
        .collect();

    let mut migrated_ids: Vec<String> = Vec::new();
    // Set when the rename/remove work itself errored — distinct from "nothing
    // was adopted", which is the expected outcome for an all-recreate group.
    let mut docker_work_failed = false;

    // ── 4. Docker import ─────────────────────────────────────────────────
    if group.node_id == "local" {
        // Local: perform Docker ops directly
        match do_local_import(state, project_id, &group.containers, &recreate_services, &compose_yaml, &env_content)
            .await
        {
            Ok((ids, local_warnings)) => {
                migrated_ids = ids;
                warnings.extend(local_warnings);
            }
            Err(e) => {
                docker_work_failed = true;
                warnings.push(format!("local docker import partial failure: {e}"));
            }
        }
    } else {
        // Master copy first (env_content moves into the agent request below):
        // start/recreate of remote compose projects read this dir, so it must
        // mirror the local layout — compose.yaml + .env + snapshot.
        ensure_project_dir_and_env(project_id);
        let _ =
            std::fs::write(litebin_common::types::projects_dir().join(project_id).join("compose.yaml"), &compose_yaml);
        if let Some(env) = &env_content {
            let _ = std::fs::write(litebin_common::types::projects_dir().join(project_id).join(".env"), env);
        }
        crate::routes::manage::helpers::write_local_env_snapshot(project_id);

        let agent = remote_agent.as_ref().ok_or_else(|| format!("no client for node {}", group.node_id))?;
        let import_request = litebin_common::agent_api::ImportRequest {
            project_id: project_id.to_string(),
            network_name,
            containers: container_specs,
            recreate: recreate_services.clone(),
            compose_yaml: Some(compose_yaml.clone()),
            env_content,
        };
        match agent.import(&import_request).await {
            Ok(body) => {
                migrated_ids = body.results.iter().filter(|r| r.ok).map(|r| r.container_id.clone()).collect();
                for err in body.errors {
                    warnings.push(err);
                }
            }
            Err(nodes::client::AgentClientError::Status { code, .. }) => {
                docker_work_failed = true;
                warnings.push(format!("agent import returned status {code}"));
            }
            Err(e) => {
                docker_work_failed = true;
                warnings.push(format!("agent import request failed: {e}"));
            }
        }
    }

    // ── 5. Sanitized recreation of consented services ─────────────────────
    // The originals were stopped + removed above; create their replacements
    // through the standard start path (local) or the agent's batch-run (remote).
    let mut recreate_error: Option<String> = None;
    if !recreate_services.is_empty() {
        let project_row = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.db)
            .await;
        match project_row {
            Ok(Some(project)) if group.node_id == "local" => {
                let services: std::collections::HashSet<String> = recreate_services.iter().cloned().collect();
                let opts = StartServicesOpts { pull_images: false, services: Some(services), ..Default::default() };
                if let Err(e) = start_services(state, &project, opts).await {
                    recreate_error = Some(format!("recreate failed: {}", e.message()));
                }
            }
            Ok(Some(project)) => match remote_agent.as_ref() {
                Some(agent) => {
                    if let Err(e) =
                        recreate_remote_services(state, &project, agent, &compose_yaml, &recreate_services).await
                    {
                        recreate_error = Some(e);
                    }
                }
                None => recreate_error = Some(format!("no client for node {}", group.node_id)),
            },
            Ok(None) => recreate_error = Some("project row vanished during import".into()),
            Err(e) => recreate_error = Some(format!("reload project row: {e}")),
        }
    }

    // ── 6. Hard-failure rollback ─────────────────────────────────────────
    // Docker-work errors, recreate failures, or zero containers touched mean
    // the import failed outright (an all-recreate group adopts nothing — that
    // alone is not a failure). Undo the partial state; flagged originals are
    // already gone, so their replacements + the proxy sidecar are removed.
    if docker_work_failed || recreate_error.is_some() || (migrated_ids.is_empty() && recreate_services.is_empty()) {
        let specs: Vec<_> = group
            .containers
            .iter()
            // Flagged originals were removed by design — no rename-back for them.
            .filter(|c| c.recreate_reasons.is_empty())
            .map(|c| litebin_common::agent_api::ContainerUndoSpec {
                container_id: c.container_id.clone(),
                original_name: c.original_name.clone(),
                managed_name: container_name(project_id, &c.service_name, None),
            })
            .collect();
        let mut remove_names: Vec<_> =
            recreate_services.iter().map(|svc| container_name(project_id, svc, None)).collect();
        remove_names.push(container_name(project_id, litebin_common::types::DOCKER_PROXY_SERVICE, None));
        if let Some(err) = recreate_error {
            warnings.push(format!(
                "{err}; the recreated service's original container was removed and could not be replaced — \
                 the rollback removed the stored compose and project rows with it"
            ));
        }
        match super::undo::perform_import_undo(state, project_id, node_id_for_db.as_deref(), specs, remove_names).await
        {
            Ok((_, undo_warnings)) => {
                warnings.extend(undo_warnings);
                sqlx::query("DELETE FROM projects WHERE id = ?")
                    .bind(project_id)
                    .execute(&state.db)
                    .await
                    .map_err(|e| format!("rollback db delete: {e}"))?;
                let detail = warnings.join("; ");
                return Err(format!("import failed and was rolled back ({detail})"));
            }
            // The node couldn't be reached for the rename-back. Keep the rows:
            // renamed containers must stay owned by a project or the janitor's
            // orphan reaper would sweep them. Undo or delete once the node is back.
            Err(e) => {
                // `importing` blocks both undo and start — move the row to a
                // state the recovery paths accept.
                if let Err(status_err) = status::set_project_degraded_only(&state.db, project_id).await {
                    tracing::warn!(project_id, error = %status_err, "import: could not mark stuck project degraded");
                }
                return Err(format!(
                    "import failed and the rollback could not reach the node ({e}); \
                     the partial project was left in place (marked degraded) so its containers stay managed — \
                     undo the import or delete the project once the node is reachable"
                ));
            }
        }
    }

    // Transition project status from Importing → derived status.
    status::derive_and_set_project_status(&state.db, project_id).await;

    // Record the adoption in the import history (survives undo + deletion so
    // the import screen can show what happened). Best-effort — history must
    // never fail an import. Re-importing the same id clears the undone mark.
    // Groups imported with recreation are never undoable.
    if let Err(e) = sqlx::query(
        "INSERT INTO import_history (project_id, node_id, imported_at, recreated_services) VALUES (?, ?, ?, ?) \
         ON CONFLICT(project_id) DO UPDATE SET \
           node_id = excluded.node_id, imported_at = excluded.imported_at, undone_at = NULL, \
           recreated_services = excluded.recreated_services",
    )
    .bind(project_id)
    .bind(&group.node_id)
    .bind(now)
    .bind(recreate_services.len() as i64)
    .execute(&state.db)
    .await
    {
        tracing::warn!(project_id, error = %e, "import: failed to record history");
    }

    // The sanitized replacements belong in the imported count too — pick up
    // the new container ids the start path wrote into the recreated rows.
    let mut imported_ids = migrated_ids;
    let mut recreated_ok: Vec<String> = Vec::new();
    // `recreate_error` is always None here — the rollback block above returns
    // on both arms when a recreate failed.
    if !recreate_services.is_empty() {
        for svc in &recreate_services {
            // `container_id` is NULL-able; a missing row and NULL both mean
            // "replacement not running".
            let cid: Option<String> = sqlx::query_scalar(
                "SELECT container_id FROM project_services WHERE project_id = ? AND service_name = ?",
            )
            .bind(project_id)
            .bind(svc)
            .fetch_one(&state.db)
            .await
            .ok()
            .flatten();
            if let Some(cid) = cid {
                imported_ids.push(cid);
                recreated_ok.push(svc.clone());
            }
        }
    }

    // Remote agents track project meta (auto-start, background, raw ports,
    // docker-observe) separately — refresh it after a successful import.
    if group.node_id != "local" {
        crate::cloudflare_router::push_project_meta_to_agent(
            &group.node_id,
            &state.db,
            &state.node_clients,
            &state.config,
        )
        .await;
    }

    Ok((
        ImportedGroup {
            project_id: project_id.clone(),
            node_id: group.node_id.clone(),
            containers_imported: imported_ids,
            recreated_services: recreated_ok,
            warnings,
        },
        group.setup_routing && !is_background,
    ))
}

/// Recreate flagged services on a remote node through the agent's batch-run —
/// the same path a dashboard recreate takes.
async fn recreate_remote_services(
    state: &AppState,
    project: &crate::db::models::Project,
    agent: &nodes::client::AgentClient,
    compose_yaml: &str,
    recreate_services: &[String],
) -> Result<(), String> {
    let svc_names: Vec<String> =
        sqlx::query_scalar("SELECT service_name FROM project_services WHERE project_id = ? ORDER BY service_name")
            .bind(&project.id)
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("recreate: load service names: {e}"))?;
    let host_network = crate::capabilities::has_capability(
        &state.db,
        &project.id,
        litebin_common::capabilities::ProjectCapability::HostNetwork,
    )
    .await
    .unwrap_or(false);
    let payload = crate::routes::manage::multi_service::build_batch_run_payload(
        &state.db,
        crate::routes::manage::multi_service::BatchRunInputs {
            project_id: project.id.clone(),
            compose_yaml: compose_yaml.to_string(),
            service_order: svc_names,
            target_services: Some(recreate_services.to_vec()),
            allow_raw_ports: Some(project.allow_raw_ports),
            docker_observe: Some(true),
            host_network: Some(host_network),
            is_background: project.is_background,
            force_pull: false,
            stage_only: false,
            node_id: project.node_id.clone(),
        },
    )
    .await
    .map_err(|e| format!("recreate: batch-run payload: {e}"))?;

    let result = agent.batch_run(&payload).await.map_err(|e| format!("recreate failed: {e}"))?;
    let mut errors = Vec::new();
    for svc in &result.services {
        if let Some(cid) = svc.container_id.as_deref()
            && let Err(e) = status::set_service_running(
                &state.db,
                &project.id,
                &svc.service_name,
                cid,
                svc.mapped_port.map(i64::from),
            )
            .await
        {
            tracing::warn!(project_id = %project.id, service = %svc.service_name, error = %e, "import: failed to record recreated service");
        }
        if let Some(error) = svc.error.as_deref() {
            errors.push(format!("{}: {error}", svc.service_name));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(format!("recreate failed: {}", errors.join("; "))) }
}

/// Capture the runtime env (`KEY=VALUE` from docker inspect) for the given
/// services: flagged recreate-consent services (baked into their sanitized
/// recreation) and single-container imports (baked into the reconstructed
/// compose). Local node inspects directly; remote nodes go through the agent.
/// A failure leaves env empty — local per container, all services when the
/// agent request fails.
pub(super) async fn capture_service_envs(
    state: &AppState,
    node_id: &str,
    services: &[&litebin_common::scan::ScanContainer],
) -> std::collections::HashMap<String, Vec<String>> {
    let mut env_map = std::collections::HashMap::new();
    if services.is_empty() {
        return env_map;
    }

    let pairs: Vec<(String, Vec<String>)> = if node_id == "local" {
        let mut out = Vec::new();
        // Image env fetched once per image: only env that differs from it is
        // user-set — the rest re-applies from the image on recreate.
        let mut image_envs: std::collections::HashMap<String, Option<Vec<String>>> = std::collections::HashMap::new();
        for c in services {
            match state.docker.inspect_container(&c.container_id).await {
                Ok(inspect) => {
                    let config = inspect.config.as_ref();
                    let image = config.and_then(|cfg| cfg.image.clone()).unwrap_or_default();
                    let image_env = match image_envs.entry(image.clone()) {
                        std::collections::hash_map::Entry::Occupied(o) => o.get().clone(),
                        std::collections::hash_map::Entry::Vacant(v) => {
                            let fetched =
                                if image.is_empty() { None } else { state.docker.inspect_image_env(&image).await };
                            v.insert(fetched.clone());
                            fetched
                        }
                    };
                    let env = litebin_common::docker::user_env_from_inspect(
                        &config.and_then(|cfg| cfg.env.clone()).unwrap_or_default(),
                        image_env.as_deref(),
                        config.and_then(|cfg| cfg.hostname.as_deref()),
                    );
                    out.push((c.service_name.clone(), env));
                }
                Err(e) => {
                    tracing::warn!(service = %c.service_name, error = %e, "import: env capture failed");
                    out.push((c.service_name.clone(), Vec::new()));
                }
            }
        }
        out
    } else {
        let ids: Vec<&str> = services.iter().map(|c| c.container_id.as_str()).collect();
        let node = match get_node_from_db(&state.db, node_id).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(node_id, error = %e.message(), "import: env capture node lookup failed");
                return env_map;
            }
        };
        let Ok(client) = nodes::client::get_node_client(&state.node_clients, node_id) else {
            return env_map;
        };
        let agent = nodes::client::AgentClient::new(client, &node, &state.config);
        match agent.containers_env(&ids).await {
            Ok(resp) => {
                let by_id: std::collections::HashMap<String, Vec<String>> = resp.envs.into_iter().collect();
                services
                    .iter()
                    .map(|c| (c.service_name.clone(), by_id.get(&c.container_id).cloned().unwrap_or_default()))
                    .collect()
            }
            Err(e) => {
                tracing::warn!(node_id, error = %e, "import: env capture agent request failed");
                Vec::new()
            }
        }
    };

    for (service, env) in pairs {
        env_map.insert(service, env);
    }
    env_map
}

/// Resolve the compose.yaml a group will be stored with: fetch the original
/// (agent for remote nodes, filesystem or docker-socket helper for local)
/// when the group came from a compose file, rewrite `build:` → `image:` from
/// the running containers and relative binds → absolute; otherwise
/// reconstruct it from inspect data.
/// Shared by the import and the pre-import preview.
/// Returns `(compose_yaml, env_content, warnings)`.
pub(super) async fn resolve_group_compose(
    state: &AppState,
    node_id: &str,
    compose_file_found: bool,
    compose_working_dir: Option<&str>,
    containers: &[litebin_common::scan::ScanContainer],
    env_map: &std::collections::HashMap<String, Vec<String>>,
) -> (String, Option<String>, Vec<String>) {
    let mut warnings = Vec::new();
    if compose_file_found && let Some(dir) = compose_working_dir {
        match fetch_compose_file_from_agent(state, node_id, dir).await {
            Ok((Some(raw), env)) => {
                let (yaml, warning) = resolve_compose_yaml(raw, containers, env_map);
                if let Some(w) = warning {
                    warnings.push(w);
                }
                return (yaml, env, warnings);
            }
            Ok((None, env)) => {
                warnings.push("compose.yaml not readable on the node; reconstructing from inspect data".into());
                return (reconstruct_compose_yaml(containers, env_map), env, warnings);
            }
            Err(e) => {
                warnings.push(format!("failed to fetch compose.yaml from agent: {e}; reconstructing"));
                return (reconstruct_compose_yaml(containers, env_map), None, warnings);
            }
        }
    }
    (reconstruct_compose_yaml(containers, env_map), None, warnings)
}

/// Perform the Docker-side import for a local node:
/// rename containers, create network, connect them, write files.
/// Flagged (recreate-consent) services are stopped + removed instead — the
/// orchestrator creates their sanitized replacements right after.
async fn do_local_import(
    state: &AppState,
    project_id: &str,
    containers: &[litebin_common::scan::ScanContainer],
    recreate: &[String],
    compose_yaml: &str,
    env_content: &Option<String>,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let network_name = project_network_name(project_id, None);
    let mut warnings = Vec::new();

    // Create per-project network
    state.docker.ensure_project_network(project_id, None).await?;

    let mut migrated = Vec::new();

    for c in containers {
        if recreate.iter().any(|svc| svc == &c.service_name) {
            // Recreate-consent: remove the original; a sanitized replacement
            // is created from the stored compose right after the group work.
            if let Err(e) = state.docker.stop_container(&c.container_id).await {
                tracing::warn!(service = %c.service_name, error = %e, "local import: stop before recreate failed (remove may still succeed)");
            }
            match state.docker.remove_container(&c.container_id).await {
                Ok(()) => {
                    tracing::info!(service = %c.service_name, container_id = %c.container_id, "local import: removed for sanitized recreation");
                }
                // A surviving original would run next to its sanitized
                // replacement — hard-fail so the import rolls back.
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "cannot remove '{}' ({}) before recreation: {e} — the original container must not outlive its replacement",
                        c.service_name,
                        c.container_id
                    ));
                }
            }
            continue;
        }

        let new_name = container_name(project_id, &c.service_name, None);

        // Rename (live — zero downtime)
        if let Err(e) = state.docker.rename_container(&c.container_id, &new_name).await {
            tracing::warn!(
                error = %e,
                container_id = %c.container_id,
                "local import: rename failed"
            );
            warnings.push(format!("rename {} -> {}: {}", c.container_id, new_name, e));
            continue;
        }

        // Connect to litebin project network
        if let Err(e) = state.docker.connect_container_to_network(&c.container_id, &network_name).await {
            tracing::warn!(
                error = %e,
                container = %new_name,
                "local import: network connect failed"
            );
        }

        migrated.push(c.container_id.clone());
    }

    // Connect orchestrator itself to the new network
    let orchestrator_name =
        std::env::var("ORCHESTRATOR_CONTAINER_NAME").unwrap_or_else(|_| "litebin-orchestrator".into());
    let _ = state.docker.connect_container_to_network(&orchestrator_name, &network_name).await;

    // Write files to projects/{id}/
    ensure_project_dir_and_env(project_id);
    let project_dir = std::path::PathBuf::from("projects").join(project_id);

    let _ = std::fs::write(project_dir.join("compose.yaml"), compose_yaml);
    if let Some(content) = env_content {
        let _ = std::fs::write(project_dir.join(".env"), content);
    }
    // Snapshot the .env as applied so the import doesn't read as pending-apply.
    crate::routes::manage::helpers::write_local_env_snapshot(project_id);

    Ok((migrated, warnings))
}

/// Fetch compose.yaml and .env content for a node: direct filesystem read
/// when the recorded dir is visible in this container, falling back to the
/// docker-socket helper (local node reads here; remote nodes do the same
/// inside their agent).
///
/// Returns `(compose_yaml, env_content)` — either may be None if the file wasn't found.
async fn fetch_compose_file_from_agent(
    state: &AppState,
    node_id: &str,
    working_dir: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if node_id == "local" {
        // Local node: read directly when the recorded dir is visible in this
        // namespace; otherwise read through a bind-mount helper over the
        // docker socket (the daemon resolves the host path).
        let dir = std::path::Path::new(working_dir);
        let compose_yaml = if dir.is_absolute() {
            litebin_common::types::find_compose_file(dir).and_then(|name| std::fs::read_to_string(dir.join(name)).ok())
        } else {
            None
        };
        let env_content = if dir.is_absolute() { std::fs::read_to_string(dir.join(".env")).ok() } else { None };
        if compose_yaml.is_some() {
            return Ok((compose_yaml, env_content));
        }
        let (helper_compose, helper_env) = state.docker.read_host_compose_file(working_dir).await;
        return Ok((helper_compose, helper_env.or(env_content)));
    }

    // Remote agent: fetch via HTTP
    let node = sqlx::query_as::<_, litebin_common::types::Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("node '{}' not found", node_id))?;

    let client = nodes::client::get_node_client(&state.node_clients, node_id)
        .map_err(|e| anyhow::anyhow!("no client for node {}: {}", node_id, e))?;
    let agent = nodes::client::AgentClient::new(client, &node, &state.config);

    let body =
        agent.compose_file(working_dir).await.map_err(|e| anyhow::anyhow!("compose-file request failed: {e}"))?;

    Ok((body.compose_yaml, body.env_content))
}
