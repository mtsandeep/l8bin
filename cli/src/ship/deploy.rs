use std::path::Path;

use anyhow::Result;
use colored::Colorize;
use dialoguer::{MultiSelect, Select};
use litebin_common::types::ProjectStatus;

use crate::auth;
use crate::live::Board;

use super::ComposeDeployOpts;
use super::build_upload::{
    Delivery, ImageJob, build_image, collect_build_infos, deliver_image, prepare_compose_deployment,
    services_with_build_and_image, submit_compose,
};
use super::env::EnvSource;
use super::flow::{await_runtime_config_and_start, poll_deploy_status, resolve_upload_mode, select_target_node};
use super::public_service::{auto_pick_public_service, pick_public_service};
use super::ui::{
    ShipTimer, pausing, print_building_services, print_compose_build_summary, resolve_live_url, resolve_node_name,
    resolve_platform, show_env_path, spinner, start_buildkit_stop, stop_buildkit,
};
use super::validate::validate_compose_for_deploy;

// ── Build & deploy ───────────────────────────────────────────────────────────

/// A successful interactive deploy binds the repo: write `l8b.toml` so the
/// next `l8b ship` defaults to this project. Best-effort.
fn record_ship_deploy(project_dir: &Path, project_id: &str, node: Option<&str>, server: &str) {
    match crate::project_config::record_deploy(project_dir, project_id, node, Some(server)) {
        Ok(true) => println!(
            "  {} Wrote {} — future ships default to this project",
            "::".dimmed(),
            crate::project_config::FILE_NAME
        ),
        Ok(false) => {}
        Err(e) => println!("  {} Could not write {}: {}", "!".yellow(), crate::project_config::FILE_NAME, e),
    }
    offer_save_destination(project_dir, project_id, node, server);
}

/// Offer to save a server no destination or anchor claims as a destination.
fn offer_save_destination(project_dir: &Path, project_id: &str, node: Option<&str>, server: &str) {
    let merged = crate::project_config::load_merged(project_dir);
    let known = merged.destinations.values().any(|(d, _)| d.server == server)
        || (merged.destinations.is_empty() && merged.server.as_deref() == Some(server));
    if known {
        return;
    }

    let confirmed = crate::live::answer_or(
        dialoguer::Confirm::new()
            .with_prompt(format!("Save '{}' as a destination for this repo?", server))
            .default(true)
            .interact(),
        false,
    );
    if !confirmed {
        println!("  {} Not saved — rerun ship to target it again", "::".dimmed());
        return;
    }

    let default_name = crate::project_config::destination_name_from_url(server);
    let name: String = crate::live::answer_or(
        dialoguer::Input::new()
            .with_prompt("Destination name")
            .default(default_name)
            .validate_with(|s: &String| {
                if crate::config::is_valid_slug(s) { Ok(()) } else { Err("lowercase letters, digits, hyphens only") }
            })
            .interact_text(),
        String::new(),
    );
    if name.is_empty() {
        return;
    }

    let dest = crate::project_config::Destination {
        server: server.to_string(),
        project: Some(project_id.to_string()),
        node: node.map(str::to_string),
    };
    match crate::project_config::save_destination(project_dir, &name, dest) {
        Ok(_) => println!(
            "  {} Saved destination '{}' → {} (local, not committed) — future ships can pick it from the list",
            "✓".green(),
            name,
            crate::project_config::LOCAL_FILE_NAME
        ),
        Err(e) => println!("  {} Could not save destination: {}", "!".yellow(), e),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_and_deploy(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &Path,
    port: Option<u16>,
    compose_file: Option<&[String]>,
    is_background: bool,
    env_source: EnvSource,
    is_new_project: bool,
    node_id: Option<&str>,
    current_public_service: Option<&str>,
    opts: super::ShipOpts,
) -> Result<(Option<String>, ShipTimer)> {
    let mut timer = ShipTimer::default();
    // Sticky project node wins; else destination node for this server.
    let dest_node = crate::project_config::resolve_stored_node_for_server(project_dir, server);
    let selected_node = select_target_node(client, server, dest_node.as_deref().or(node_id)).await?;
    let nodes = auth::fetch_online_nodes(client, server).await;
    let upload_mode = resolve_upload_mode(&nodes, selected_node.as_deref(), false, crate::upload::UploadMode::Auto);

    if let Some(compose_files) = super::ui::resolve_compose_files(project_dir, compose_file) {
        let platform = resolve_platform(&nodes, selected_node.as_deref());
        let url = deploy_compose(
            client,
            server,
            project_id,
            project_dir,
            &compose_files,
            is_new_project,
            is_background,
            env_source,
            selected_node.as_deref(),
            &nodes,
            platform.as_deref(),
            upload_mode,
            current_public_service,
            opts,
            &mut timer,
        )
        .await?;
        return Ok((url, timer));
    }

    println!("  🔍 Analyzing project...");
    let info = crate::build::detect_project(project_dir)
        .unwrap_or_else(|_| crate::build::ProjectInfo { project_type: "Unknown".to_string(), package: String::new() });
    let has_dockerfile = project_dir.join("Dockerfile").exists();

    if has_dockerfile {
        println!("  🔍 {} (using Dockerfile)", format!("Detected {}", info.project_type).dimmed());
    } else {
        println!("  🔍 {}", format!("Detected {}", info.project_type).dimmed());
        if !info.package.is_empty() {
            println!("  📦 Package: {}", info.package.dimmed());
        }
    }

    let env_files = super::env::resolve_env_files_with_default(project_dir, &env_source, true, false, !is_new_project)?;

    // Runtime-env checkpoint for single-image redeploys, after build-env selection
    // (same order as the first-deploy flow). Compose asks in `deploy_compose`.
    if !is_new_project {
        super::flow::maybe_update_runtime_env(client, server, project_id, None).await?;
    }

    if cfg!(target_os = "windows") && !has_dockerfile {
        let masked = crate::build::gitignored_dirs(project_dir);
        if !masked.is_empty() {
            println!("  🪟  Windows detected — masking [{}]", masked.join(", ").dimmed());
        } else {
            println!("  🪟  Windows detected — using Docker for Railpack");
        }
    }

    let push_reg = if matches!(upload_mode, crate::upload::UploadMode::Auto) {
        crate::commands::build::fetch_push_default(client, server).await
    } else {
        None
    };
    let image_tag = if let Some(ref pd) = push_reg {
        pd.image_tag(project_id, project_dir)
    } else {
        format!("{}/{}:latest", crate::config::IMAGE_PREFIX, project_id)
    };
    let platform = {
        let p = resolve_platform(&nodes, selected_node.as_deref());
        if let Some(ref plat) = p {
            println!("  {} Target platform: {}", "::".dimmed(), plat.cyan());
        }
        p
    };

    let build_env = crate::build::BuildEnv { context_files: env_files, external_files: Vec::new() };
    let job = ImageJob {
        names: project_id.to_string(),
        shared: false,
        dir: project_dir.to_path_buf(),
        dockerfile: None,
        image_tag,
        env: build_env,
    };
    let delivery = Delivery {
        client,
        server,
        project_id,
        node_id: selected_node.as_deref(),
        mode: upload_mode,
        push_reg: push_reg.as_ref(),
        ci_mode: false,
    };
    if !is_background {
        crate::https::begin(client, server, project_id, selected_node.as_deref());
    }
    let board = Board::open(&[project_id.to_string()], !opts.verbose);
    let delivered = async {
        let build_started = std::time::Instant::now();
        let built = build_image(board.row(0), job, platform.as_deref(), false).await?;
        timer.add_build(build_started.elapsed());
        // Image is in Docker's store, so BuildKit is no longer needed.
        start_buildkit_stop(board.is_live());

        let (image_id, node, took) = deliver_image(board.row(0), &built, &delivery).await?;
        timer.add_upload(took);
        Ok::<_, anyhow::Error>((image_id, node))
    }
    .await;
    board.close();
    let (image_id, uploaded_node) = delivered?;
    // Deploy where the broker put the image.
    let selected_node = uploaded_node.or(selected_node);

    let deploy_spinner = spinner("  🚢 {spinner} {msg}");
    deploy_spinner.set_message(if is_new_project { "Staging deployment..." } else { "Deploying..." });
    let start_started = std::time::Instant::now();
    let deploy_resp = crate::deploy::redeploy(
        client,
        server,
        project_id,
        &image_id,
        port,
        is_background,
        selected_node.as_deref(),
        None,
        None,
        None,
        None,
        &[],
        is_new_project,
    )
    .await?;
    timer.add_start(start_started.elapsed());

    let url = finish_deploy_response(
        client,
        server,
        project_id,
        selected_node.as_deref(),
        &nodes,
        deploy_resp.status,
        deploy_resp.node_id.as_deref().or(selected_node.as_deref()),
        deploy_resp.url.as_deref(),
        deploy_resp.custom_domain.as_deref(),
        is_background,
        &deploy_spinner,
        "Deployment staged",
        "Deploy successful!",
        &format!("Deploy failed for project '{}'", project_id),
        None,
        false,
        &mut timer,
    )
    .await?;

    record_ship_deploy(project_dir, project_id, selected_node.as_deref(), server);
    Ok((url, timer))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_deploy_response(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    env_node: Option<&str>,
    nodes: &[auth::NodeInfo],
    status: ProjectStatus,
    stage_node: Option<&str>,
    api_url: Option<&str>,
    api_custom_domain: Option<&str>,
    is_background: bool,
    deploy_spinner: &indicatif::ProgressBar,
    staged_label: &str,
    success_label: &str,
    fail_label: &str,
    compose_override: Option<&[String]>,
    env_files_synced: bool,
    timer: &mut ShipTimer,
) -> Result<Option<String>> {
    if status == ProjectStatus::Unconfigured {
        deploy_spinner.finish_and_clear();
        println!("  {} {}", "✔".green(), staged_label);
        let stage_node_name = resolve_node_name(nodes, stage_node);
        let started = await_runtime_config_and_start(
            client,
            server,
            project_id,
            stage_node,
            stage_node_name,
            compose_override,
            env_files_synced,
            timer,
        )
        .await?;
        stop_buildkit();
        timer.finish();
        if !started {
            return Ok(None);
        }
        if is_background {
            return Ok(None);
        }
        return Ok(Some(resolve_live_url(client, server, project_id, api_url, api_custom_domain).await));
    }

    let env_node_name = resolve_node_name(nodes, env_node);
    if status == ProjectStatus::Deploying {
        deploy_spinner.set_message("Waiting for deployment...");
        deploy_spinner.finish_and_clear();
        poll_deploy_status(client, server, project_id, success_label, fail_label, timer).await?;
        show_env_path(server, project_id, env_node, env_node_name);
    } else {
        deploy_spinner.finish_and_clear();
        println!("  {} {}", "✔".green(), success_label);
        show_env_path(server, project_id, env_node, env_node_name);
    }
    println!();

    stop_buildkit();
    timer.finish();

    if is_background {
        return Ok(None);
    }
    Ok(Some(resolve_live_url(client, server, project_id, api_url, api_custom_domain).await))
}

#[allow(clippy::too_many_arguments)]
async fn deploy_compose(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &Path,
    compose_files: &[String],
    is_new_project: bool,
    is_background: bool,
    env_source: EnvSource,
    node_id: Option<&str>,
    nodes: &[auth::NodeInfo],
    platform: Option<&str>,
    upload_flag: crate::upload::UploadMode,
    current_public_service: Option<&str>,
    opts: super::ShipOpts,
    timer: &mut ShipTimer,
) -> Result<Option<String>> {
    let super::ShipOpts { force_build, force_pull, verbose } = opts;
    let compose = super::ui::load_compose_files(project_dir, compose_files)?;
    let selected_public = if is_background { None } else { pick_public_service(&compose, current_public_service)? };
    let mut build_infos = collect_build_infos(&compose, force_build);
    if !force_build && !is_new_project {
        let dual = services_with_build_and_image(&compose);
        if !dual.is_empty() {
            println!("  {} Service(s) [{}] define both 'build' and 'image'", "🔨".dimmed(), dual.join(", "));
            let choices = vec!["Use image from compose", "Build locally instead"];
            let pick = pausing(|| {
                Select::new()
                    .with_prompt("  🔨 How should these services deploy?")
                    .items(&choices)
                    .default(0)
                    .interact()
            })?;
            if pick == 1 {
                build_infos = collect_build_infos(&compose, true);
            }
        }
    }
    print_compose_build_summary(&compose, &build_infos);

    let mut is_partial_build = false;
    if !build_infos.is_empty() && !is_new_project && build_infos.len() >= 2 {
        let svc_names: Vec<&str> = build_infos.iter().map(|b| b.svc_name.as_str()).collect();
        loop {
            let choices = vec!["Build all", "Pick specific..."];
            let selection = pausing(|| {
                Select::new().with_prompt("  🔨 Which services to build?").items(&choices).default(0).interact()
            })?;

            match selection {
                0 => break,
                1 => {
                    let chosen = pausing(|| {
                        MultiSelect::new()
                            .with_prompt("  🔨 Select services to build [Space to select, Enter to confirm]")
                            .items(&svc_names)
                            .interact()
                    })?;
                    if chosen.is_empty() {
                        println!(
                            "  {} {}",
                            "!".red(),
                            "No services selected. Pick at least one, or choose 'Build all'.".yellow()
                        );
                        continue;
                    }
                    let selected_names: Vec<&str> = chosen.iter().map(|&i| svc_names[i]).collect();
                    println!("  {} Building: {}", "::".dimmed(), selected_names.join(", ").dimmed());
                    build_infos = chosen.into_iter().map(|i| build_infos[i].clone()).collect();
                    is_partial_build = true;
                    break;
                }
                _ => unreachable!(),
            }
        }
    }
    // Build-time env selection first, then the runtime-env checkpoint — same
    // order as the single-image flow. Runtime env must be pushed before submit:
    // the deploy auto-starts on the server, while first deploys stage and ask
    // after submit instead.
    let root_env_paths =
        super::env::resolve_env_files_with_default(project_dir, &env_source, true, false, !is_new_project)?;
    if !is_new_project {
        super::flow::maybe_update_runtime_env(client, server, project_id, Some(compose_files)).await?;
    }

    if !is_background {
        crate::https::begin(client, server, project_id, node_id);
    }
    print_building_services(&build_infos);

    let upload_mode = resolve_upload_mode(nodes, node_id, false, upload_flag);

    let (resolved_yaml, uploaded_node) = prepare_compose_deployment(
        client,
        server,
        project_id,
        project_dir,
        &compose,
        &build_infos,
        selected_public.as_deref(),
        &root_env_paths,
        node_id,
        platform,
        upload_mode,
        false,
        !verbose,
        Some(timer),
    )
    .await?;

    let deploy_spinner = spinner("  🚢 {spinner} {msg}");
    deploy_spinner.set_message(if is_new_project { "Staging compose deployment..." } else { "Deploying compose..." });

    let capability_choice = validate_compose_for_deploy(
        client,
        server,
        project_id,
        &resolved_yaml,
        is_background,
        true,
        &[],
        &[],
        false,
        Some(&deploy_spinner),
    )
    .await?;

    let compose_label = if compose_files.len() == 1 { compose_files[0].clone() } else { compose_files.join("+") };
    let start_started = std::time::Instant::now();
    let resp = submit_compose(
        client,
        server,
        project_id,
        &compose_label,
        resolved_yaml,
        is_partial_build,
        &build_infos,
        // Pin to the node the images landed on — "auto" would re-roll the scheduler.
        uploaded_node.as_deref().or(node_id),
        // Interactive deploys always stage first so the env-edit checkpoint fires
        // (user updates the node .env, then starts) — for both first deploy and redeploy.
        true,
        is_background,
        &capability_choice.grants,
        &capability_choice.deferred,
        capability_choice.strip_host_ports,
        force_pull,
        // Ship has no sleep options: a redeploy keeps what the project has.
        None,
    )
    .await?;
    timer.add_start(start_started.elapsed());

    let resp_status: ProjectStatus = resp["status"]
        .as_str()
        .and_then(|s| serde_json::from_value(serde_json::json!(s)).ok())
        .unwrap_or(ProjectStatus::Stopped);
    let resp_node = resp["node_id"].as_str().or(node_id);

    let url = if capability_choice.deferred.is_empty() {
        finish_deploy_response(
            client,
            server,
            project_id,
            resp_node,
            nodes,
            resp_status,
            resp_node,
            resp["url"].as_str(),
            resp["custom_domain"].as_str(),
            is_background,
            &deploy_spinner,
            "Compose deployment staged",
            "Compose deploy successful!",
            &format!("Compose deploy failed for project '{}'", project_id),
            Some(compose_files),
            // The redeploy path synced compose env files before submit
            // (maybe_update_runtime_env) — skip the duplicate upload.
            !is_new_project,
            timer,
        )
        .await?
    } else {
        // The env-edit checkpoint's "Start containers now" would only hit the
        // capability start gate — print the grant path instead.
        deploy_spinner.finish_and_clear();
        print_deferred_staged(project_id, &capability_choice.deferred);
        resp["url"].as_str().map(|s| s.to_string())
    };

    if capability_choice.strip_host_ports {
        println!(
            "  {} Host port bindings were removed from the stored compose — change HOST:CONTAINER mappings \
             (e.g. \"8080:8080\" → \"8080\") locally to skip this prompt next time.",
            "::".dimmed()
        );
    }

    record_ship_deploy(project_dir, project_id, resp_node, server);
    Ok(url)
}

/// What to print after a deferred staging: the project is on the server but
/// cannot start until the grants exist.
fn print_deferred_staged(project_id: &str, deferred: &[String]) {
    println!("  {} Staged '{}' — images and compose are on the server", "::".dimmed(), project_id);
    println!(
        "  {} Starts are blocked until {} {} granted:",
        "!".yellow(),
        deferred.join(", "),
        if deferred.len() == 1 { "is" } else { "are" }
    );
    println!(
        "     Dashboard → project → Settings → Capabilities → Grant, or re-run ship and choose \"Grant and deploy\""
    );
    println!("    Then start with: l8b start {project_id}   (push runtime env first with `l8b env push` if needed)");
}

/// Capabilities that were deferred (staged without granting) by a
/// non-interactive compose deploy.
pub struct ComposeDeployOutcome {
    pub deferred_capabilities: Vec<String>,
}

/// Non-interactive compose deploy for CI/`deploy` command usage.
#[allow(clippy::too_many_arguments)]
pub async fn deploy_compose_noninteractive(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &Path,
    compose_files: &[String],
    _is_new_project: bool,
    opts: ComposeDeployOpts,
    platform: Option<&str>,
) -> Result<ComposeDeployOutcome> {
    let compose = super::ui::load_compose_files(project_dir, compose_files)?;
    let selected_public = if opts.is_background { None } else { auto_pick_public_service(&compose) };
    let mut build_infos = collect_build_infos(&compose, opts.force_build);

    let is_partial_build = if let Some(ref targets) = opts.target_services {
        if !targets.is_empty() {
            build_infos.retain(|b| targets.iter().any(|t| t == &b.svc_name));
            true
        } else {
            false
        }
    } else {
        false
    };

    print_compose_build_summary(&compose, &build_infos);
    if !opts.is_background {
        crate::https::begin(client, server, project_id, opts.node_id.as_deref());
    }
    print_building_services(&build_infos);

    let root_env_paths = super::env::resolve_env_files(project_dir, &opts.env_source, false, true)?;
    let (resolved_yaml, uploaded_node) = prepare_compose_deployment(
        client,
        server,
        project_id,
        project_dir,
        &compose,
        &build_infos,
        selected_public.as_deref(),
        &root_env_paths,
        opts.node_id.as_deref(),
        platform,
        opts.upload,
        true,
        false,
        None,
    )
    .await?;

    println!("  {} Deploying compose...", "🚢".dimmed());
    let capability_choice = validate_compose_for_deploy(
        client,
        server,
        project_id,
        &resolved_yaml,
        opts.is_background,
        false,
        &opts.grant_capabilities,
        &opts.defer_capabilities,
        opts.strip_host_ports,
        None,
    )
    .await?;
    let compose_label = if compose_files.len() == 1 { compose_files[0].clone() } else { compose_files.join("+") };
    let resp = submit_compose(
        client,
        server,
        project_id,
        &compose_label,
        resolved_yaml,
        is_partial_build,
        &build_infos,
        // Pin to the node the images landed on — "auto" would re-roll the scheduler.
        uploaded_node.as_deref().or(opts.node_id.as_deref()),
        opts.stage_only,
        opts.is_background,
        &capability_choice.grants,
        &capability_choice.deferred,
        capability_choice.strip_host_ports,
        opts.force_pull,
        opts.auto_stop_enabled,
    )
    .await?;

    if let Some(warnings) = resp["warnings"].as_array() {
        for w in warnings.iter().filter_map(|w| w.as_str()) {
            println!("  {} {}", "!".yellow(), w);
        }
    }

    println!("  {} Compose deploy submitted.", "🚢".dimmed());
    stop_buildkit();
    Ok(ComposeDeployOutcome { deferred_capabilities: capability_choice.deferred })
}
