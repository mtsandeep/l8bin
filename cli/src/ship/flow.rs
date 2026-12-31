use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::{Confirm, Input, Select};
use litebin_common::types::{ProjectStatus, TokenScope};
use serde_json::json;

use crate::auth;

use super::ui::{
    ShipTimer, pause, pausing, print_live_url, print_no_managed_url, project_is_staged, resolve_app_port,
    resolve_node_name, short_image, show_env_path, spinner,
};

/// True when an API error is an auth rejection (expired token / 401).
fn is_auth_rejected(e: &anyhow::Error) -> bool {
    let msg = format!("{e:#}").to_lowercase();
    msg.contains("401") || msg.contains("unauthorized") || msg.contains("expired")
}

/// Offer to fix rejected credentials inline: re-pair, switch to another stored
/// server, or add a new one. Replaces `client`/`server` and returns true when
/// the caller should retry; false on cancel.
async fn repair_credentials(client: &mut reqwest::Client, server: &mut String) -> Result<bool> {
    let mut items = vec![format!("Re-pair with {server}")];
    let others: Vec<String> = crate::config::CredentialStore::load()
        .logged_in_servers()
        .into_iter()
        .filter(|s| **s != crate::config::normalize_server(server))
        .cloned()
        .collect();
    items.extend(others.iter().cloned());
    let add_idx = items.len();
    items.push("Add a new server…".to_string());
    let cancel_idx = items.len();
    items.push("Cancel".to_string());
    let pick = Select::new().with_prompt("Credentials rejected").items(&items).default(0).interact()?;

    let re_pair = pick == 0;
    if pick == cancel_idx {
        return Ok(false);
    }
    if pick == add_idx {
        *server = prompt_server_url()?;
    } else if !re_pair {
        *server = others[pick - 1].clone();
    }

    let store = crate::config::CredentialStore::load();
    let paired = store.is_logged_in(server);
    if re_pair || !paired {
        auth::login_interactive(server, "manage").await?;
    }
    let auth = crate::config::CredentialStore::load().get(server).and_then(|c| c.auth_header()).unwrap_or_default();
    *client = auth::client_for(auth)?;
    Ok(true)
}

#[derive(serde::Deserialize)]
pub(super) struct ProjectInfo {
    pub id: String,
    pub status: ProjectStatus,
    pub node_id: Option<String>,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub is_staged: bool,
    #[serde(default)]
    pub custom_domain: Option<String>,
    #[serde(default)]
    pub public_stats: Option<litebin_common::types::ServiceInfo>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    client: &reqwest::Client,
    server: &str,
    path_override: Option<&str>,
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    secret_override: Vec<PathBuf>,
    no_env: bool,
    token_auth: bool,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    let project_dir = Path::new(path_override.unwrap_or("."));
    let env_source = super::env::EnvSource::from_flags(secret_override, no_env);

    let mut server = server.to_string();
    let mut client = client.clone();
    let projects_json = loop {
        // Project-bound token: one destination, no New/Existing menu.
        if let Some((project_id, scope)) = bound_token(&client, &server).await {
            return scoped_flow(
                &client,
                &server,
                project_dir,
                port_override,
                compose_file,
                &env_source,
                scope,
                &project_id,
                ship_opts,
            )
            .await;
        }

        match auth::api_get(&client, &server, "/projects").await {
            Ok(json) => break json,
            Err(e) if is_auth_rejected(&e) => {
                if !repair_credentials(&mut client, &mut server).await? {
                    anyhow::bail!(
                        "credentials for {server} were rejected — pair again with `l8b setup --server {server}`"
                    );
                }
            }
            Err(e) => {
                println!("  {} Could not list projects: {}", "!".yellow(), e);
                break serde_json::json!([]);
            }
        }
    };
    let projects: Vec<ProjectInfo> = serde_json::from_value(projects_json).unwrap_or_default();

    // A repo already bound by l8b.toml (or the active destination) ships to
    // that project by default.
    let stored = crate::project_config::resolve_stored_project_for_server(project_dir, &server);
    let mut choices: Vec<String> = Vec::new();
    let mut stored_project: Option<&ProjectInfo> = None;
    let mut stored_idx: Option<usize> = None;
    if let Some(project) = stored.as_deref().and_then(|id| projects.iter().find(|p| p.id == id)) {
        stored_idx = Some(choices.len());
        stored_project = Some(project);
        choices.push(format!("{} (from {})", project.id.cyan(), crate::project_config::FILE_NAME));
    } else if let Some(id) = &stored {
        println!(
            "  {} {} names project '{}' but it is not on this server.",
            "!".yellow(),
            crate::project_config::FILE_NAME,
            id
        );
    }
    let new_idx = choices.len();
    choices.push("New project".to_string());
    choices.push("Existing project".to_string());
    let selection = Select::new().with_prompt("Deploy to").items(&choices).default(0).interact()?;

    if let Some(project) = stored_project.filter(|_| stored_idx == Some(selection)) {
        choose_action(
            &client,
            &server,
            project_dir,
            port_override,
            compose_file,
            &env_source,
            project,
            Access::Full,
            ship_opts,
        )
        .await
    } else if selection == new_idx {
        new_project_flow(&client, &server, project_dir, port_override, compose_file, &env_source, token_auth, ship_opts)
            .await
    } else {
        existing_project_flow(
            &client,
            &server,
            project_dir,
            &projects,
            port_override,
            compose_file,
            &env_source,
            ship_opts,
        )
        .await
    }
}

// ── New / existing project flows ─────────────────────────────────────────────

/// Some((id, scope)) when the credential is a deploy token bound to one project.
async fn bound_token(client: &reqwest::Client, server: &str) -> Option<(String, TokenScope)> {
    let who = auth::api_get(client, server, "/whoami").await.ok()?;
    if who["kind"].as_str() != Some("token") {
        return None;
    }
    let project_id = who["project_id"].as_str()?.to_string();
    let scope = serde_json::from_value(who["scope"].clone()).unwrap_or(TokenScope::Deploy);
    Some((project_id, scope))
}

/// Project-bound token: show the project, then the actions its scope allows.
#[allow(clippy::too_many_arguments)]
async fn scoped_flow(
    client: &reqwest::Client,
    server: &str,
    project_dir: &Path,
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    env_source: &super::env::EnvSource,
    scope: TokenScope,
    project_id: &str,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    let json = auth::api_get(client, server, &format!("/projects/{project_id}"))
        .await
        .with_context(|| format!("could not load bound project '{project_id}'"))?;
    let project: ProjectInfo =
        serde_json::from_value(json).with_context(|| format!("unexpected response for project '{project_id}'"))?;

    println!("  {} Token is scoped to project {}:", "::".dimmed(), project_id.cyan());
    println!("{}", project_row(&project));
    choose_action(
        client,
        server,
        project_dir,
        port_override,
        compose_file,
        env_source,
        &project,
        Access::Token { scope },
        ship_opts,
    )
    .await
}

/// The Deploy/Redeploy action: build and deploy the project's image.
#[allow(clippy::too_many_arguments)]
async fn deploy_existing(
    client: &reqwest::Client,
    server: &str,
    project_dir: &Path,
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    env_source: &super::env::EnvSource,
    project: &ProjectInfo,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    let existing_node = project.node_id.as_deref();
    let is_first = matches!(project.status, ProjectStatus::Pending | ProjectStatus::Unconfigured);
    let port = if project.is_background || super::ui::resolve_compose_files(project_dir, compose_file).is_some() {
        None
    } else {
        Some(resolve_app_port(project_dir, port_override)?)
    };
    let current_public = project.public_stats.as_ref().map(|s| s.service_name.as_str());
    let (url, timer) = super::deploy::build_and_deploy(
        client,
        server,
        &project.id,
        project_dir,
        port,
        compose_file,
        project.is_background,
        env_source.clone(),
        is_first,
        existing_node,
        current_public,
        ship_opts,
    )
    .await?;
    print_deploy_result(client, server, &project.id, url.as_deref(), project.is_background, &timer).await;
    Ok(())
}

async fn print_deploy_result(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    url: Option<&str>,
    is_background: bool,
    timer: &ShipTimer,
) {
    if let Some(url) = url {
        let https = crate::https::wait(client, server, project_id, crate::https::WAIT_MAX, false).await;
        print_live_url(url, https.as_ref(), Some(timer));
    } else if is_background {
        print_no_managed_url(Some(timer));
    }
}

/// The Resume-deployment action: env setup, then start containers.
async fn resume_existing(client: &reqwest::Client, server: &str, project: &ProjectInfo) -> Result<()> {
    let nodes = match project.node_id.as_deref() {
        Some(id) if id != "local" => auth::fetch_online_nodes(client, server).await,
        _ => Vec::new(),
    };
    let node_name = resolve_node_name(&nodes, project.node_id.as_deref());
    let mut timer = ShipTimer::default();
    let started = await_runtime_config_and_start(
        client,
        server,
        &project.id,
        project.node_id.as_deref(),
        node_name,
        None,
        false,
        &mut timer,
    )
    .await?;
    timer.finish();
    if started {
        let live_url = match project.custom_domain.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            _ if project.is_background => None,
            Some(d) => Some(format!("https://{d}")),
            None => Some(auth::project_live_url(&project.id, &auth::fetch_platform_domain(client, server).await)),
        };
        print_deploy_result(client, server, &project.id, live_url.as_deref(), project.is_background, &timer).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn new_project_flow(
    client: &reqwest::Client,
    server: &str,
    project_dir: &Path,
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    env_source: &super::env::EnvSource,
    token_auth: bool,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    let name: String = Input::new()
        .with_prompt("Project name")
        .default("".to_string())
        .validate_with(|input: &String| -> Result<(), &str> {
            if input.is_empty() {
                return Err("Project name is required");
            }
            if !crate::config::is_valid_slug(input) {
                return Err("Use only lowercase letters, numbers, and hyphens");
            }
            Ok(())
        })
        .interact_text()?;

    let is_background = select_background_project()?;

    let mut minted_token: Option<String> = None;
    if token_auth {
        // Project creation and token minting are session-only; the deploy
        // stages the project itself, and CI tokens come from the dashboard.
        println!("  {} Token auth: the deploy will create project {}.", "::".dimmed(), name.cyan());
        println!("  {} For a CI token, add one under Settings {} Access Tokens.", "::".dimmed(), "→".cyan());
        println!();
    } else {
        println!("  :: Creating project {}...", name.cyan());
        auth::session_post(client, server, "/projects", &json!({"id": &name, "is_background": is_background}))
            .await
            .with_context(|| format!("failed to create project '{}'", name))?;
        println!("  {} Project created", "✔".green());

        println!("  :: Generating deploy token for {}...", name.cyan());
        let token_resp = auth::session_post(
            client,
            server,
            "/deploy-tokens",
            &json!({"project_id": &name, "name": "cli-generated"}),
        )
        .await?;

        let token = token_resp["token"].as_str().unwrap_or("<error>").to_string();
        minted_token = Some(token.clone());

        println!();
        println!("  {} Deploy token generated for {}", "🔐".dimmed(), name.cyan());
        println!("  {} Save it for CI/CD:", "!".yellow());
        println!("  {}", format!("L8B_TOKEN={}", token).dimmed());
        println!();
    }

    let port = if is_background || super::ui::resolve_compose_files(project_dir, compose_file).is_some() {
        None
    } else {
        Some(resolve_app_port(project_dir, port_override)?)
    };

    let (url, timer) = super::deploy::build_and_deploy(
        client,
        server,
        &name,
        project_dir,
        port,
        compose_file,
        is_background,
        env_source.clone(),
        true,
        None,
        None,
        ship_opts,
    )
    .await?;

    print_deploy_result(client, server, &name, url.as_deref(), is_background, &timer).await;
    if let Some(token) = minted_token {
        println!("  {} Use this token to redeploy from CI/CD:", "💡".dimmed());
        println!("  {}", format!("L8B_TOKEN={token} l8b deploy --project {name}").dimmed());
    }
    println!();

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn existing_project_flow(
    client: &reqwest::Client,
    server: &str,
    project_dir: &Path,
    projects: &[ProjectInfo],
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    env_source: &super::env::EnvSource,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    if projects.is_empty() {
        anyhow::bail!("No existing projects found. Create one with the 'New project' option.");
    }

    let mut projects: Vec<&ProjectInfo> = projects.iter().collect();
    projects.sort_by(|a, b| a.id.cmp(&b.id));

    let items: Vec<String> = projects.iter().map(|p| project_row(p)).collect();

    let idx = Select::new().with_prompt("Select project").items(&items).interact()?;

    choose_action(
        client,
        server,
        project_dir,
        port_override,
        compose_file,
        env_source,
        projects[idx],
        Access::Full,
        ship_opts,
    )
    .await
}

/// One project row as shown in the select list.
fn project_row(p: &ProjectInfo) -> String {
    let status = match &p.status {
        ProjectStatus::Running => p.status.to_string().green().to_string(),
        ProjectStatus::Pending | ProjectStatus::Stopped | ProjectStatus::Unconfigured => {
            p.status.to_string().yellow().to_string()
        }
        ProjectStatus::Error | ProjectStatus::Degraded => p.status.to_string().red().to_string(),
        _ => p.status.to_string(),
    };
    let image = p.public_stats.as_ref().map(|ps| short_image(&ps.image)).unwrap_or_else(|| "—".to_string());
    let port = if p.is_background {
        "background".to_string()
    } else {
        p.public_stats.as_ref().and_then(|ps| ps.mapped_port).map(|p| format!("port {}", p)).unwrap_or("—".to_string())
    };
    format!("  {:<20} {:<12} {:<25} {}", p.id, status, image, port)
}

/// Which actions a credential may take on a project.
enum Access {
    /// Session/global: every action.
    Full,
    /// Token: lifecycle actions at manage scope, Delete at admin scope.
    Token { scope: TokenScope },
}

/// Action menu for a chosen project; `access` decides which actions are offered.
#[allow(clippy::too_many_arguments)]
async fn choose_action(
    client: &reqwest::Client,
    server: &str,
    project_dir: &Path,
    port_override: Option<u16>,
    compose_file: Option<&[String]>,
    env_source: &super::env::EnvSource,
    project: &ProjectInfo,
    access: Access,
    ship_opts: super::ShipOpts,
) -> Result<()> {
    let (manage, admin) = match access {
        Access::Full => (true, true),
        Access::Token { scope } => (scope >= TokenScope::Manage, scope >= TokenScope::Admin),
    };
    let project_id = &project.id;

    let staged = project.status == ProjectStatus::Unconfigured && project_is_staged(project);
    let awaiting_first_deploy =
        project.status == ProjectStatus::Pending || (project.status == ProjectStatus::Unconfigured && !staged);
    let mut actions: Vec<&str> = if staged {
        vec!["Resume deployment", "Redeploy"]
    } else if awaiting_first_deploy {
        vec!["Deploy"]
    } else {
        vec!["Redeploy"]
    };
    if !staged && !awaiting_first_deploy && manage {
        actions.extend(["Recreate", "Start", "Stop"]);
    }
    if admin {
        actions.push("Delete");
    }
    let action_idx = Select::new().with_prompt("Action").items(&actions).default(0).interact()?;

    match actions[action_idx] {
        "Resume deployment" => resume_existing(client, server, project).await?,
        "Deploy" | "Redeploy" => {
            deploy_existing(client, server, project_dir, port_override, compose_file, env_source, project, ship_opts)
                .await?
        }
        "Recreate" => {
            // Recreate restarts from the node's .env — offer a push first.
            maybe_update_runtime_env(client, server, project_id, compose_file).await?;
            println!("  :: Recreating {}...", project_id.cyan());
            auth::api_post_json(client, server, &format!("/projects/{}/recreate", project_id), &json!({})).await?;
            println!("  {} Recreated", "✔".green());
            println!();
        }
        "Start" => run_project_action(client, server, project_id, "start", ("Starting", "Started")).await?,
        "Stop" => run_project_action(client, server, project_id, "stop", ("Stopping", "Stopped")).await?,
        "Delete" => {
            let confirmed = Confirm::new()
                .with_prompt(format!("Delete project {}? This cannot be undone.", project_id.red()))
                .default(false)
                .interact()?;
            if !confirmed {
                println!("  Cancelled.");
                return Ok(());
            }
            println!("  :: Deleting {}...", project_id.cyan());
            auth::api_delete(client, server, &format!("/projects/{}", project_id)).await?;
            println!("  {} Deleted", "✔".green());
            println!();
        }
        _ => unreachable!(),
    }

    Ok(())
}

async fn run_project_action(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    action: &str,
    (gerund, past): (&str, &str),
) -> Result<()> {
    println!("  :: {} {}...", gerund, project_id.cyan());
    auth::api_post_json(client, server, &format!("/projects/{project_id}/{action}"), &json!({})).await?;
    println!("  {} {}", "✔".green(), past);
    println!();
    Ok(())
}

fn select_background_project() -> Result<bool> {
    let choices = ["Web app / HTTP API — expose a managed URL", "Background project — no managed URL; stays running"];
    let selection = Select::new().with_prompt("Project type").items(choices).default(0).interact()?;
    Ok(selection == 1)
}

fn handle_terminal_status(
    status: Option<&ProjectStatus>,
    project_id: &str,
    success_label: &str,
    fail_label: &str,
) -> Option<Result<()>> {
    match status {
        Some(ProjectStatus::Running) => {
            println!("  {} {}", "✔".green(), success_label);
            Some(Ok(()))
        }
        Some(ProjectStatus::Completed) => {
            println!("  {} Completed", "✔".green());
            Some(Ok(()))
        }
        Some(ProjectStatus::Error) => {
            println!("  {} {}", "✘".red(), fail_label);
            println!("     {}", format!("Check logs: l8b logs --project {}", project_id).dimmed());
            Some(Err(anyhow::anyhow!("{}", fail_label)))
        }
        Some(ProjectStatus::Stopped) => {
            let msg = format!("Project '{}' stopped after deploy", project_id);
            println!("  {} {}", "✘".red(), msg);
            println!(
                "     {}",
                format!("Check status/logs: l8b status --project {project_id} / l8b logs --project {project_id}")
                    .dimmed()
            );
            Some(Err(anyhow::anyhow!("{}", msg)))
        }
        Some(ProjectStatus::Degraded) => {
            let msg = format!("Project '{}' is degraded after deploy", project_id);
            println!("  {} {}", "!".yellow(), msg);
            println!(
                "     {}",
                format!("Check status/logs: l8b status --project {project_id} / l8b logs --project {project_id}")
                    .dimmed()
            );
            Some(Err(anyhow::anyhow!("{}", msg)))
        }
        _ => None,
    }
}

pub(super) async fn poll_deploy_status(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    success_label: &str,
    fail_label: &str,
    timer: &mut ShipTimer,
) -> Result<()> {
    let poll_started = std::time::Instant::now();
    let final_status = crate::status::poll_project_status(client, server, project_id, 120, false).await?;
    timer.add_start(poll_started.elapsed());
    if let Some(result) = handle_terminal_status(final_status.as_ref(), project_id, success_label, fail_label) {
        return result;
    }

    println!("  {} Deployment is taking longer than expected.", "!".yellow());
    let choices = vec!["Wait", "Detach"];
    let selection =
        pausing(|| Select::new().with_prompt("Continue waiting or detach?").items(&choices).default(0).interact())?;

    if selection == 0 {
        let poll_started = std::time::Instant::now();
        let final_status = crate::status::poll_project_status(client, server, project_id, 300, false).await?;
        timer.add_start(poll_started.elapsed());
        if let Some(result) = handle_terminal_status(final_status.as_ref(), project_id, success_label, fail_label) {
            return result;
        }
        println!("  Still deploying. Check status with:");
        println!("    {}", format!("l8b status --project {}", project_id).cyan());
        Ok(())
    } else {
        println!("  Detached. Check status with:");
        println!("    {}", format!("l8b status --project {}", project_id).cyan());
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn await_runtime_config_and_start(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    node_id: Option<&str>,
    node_name: Option<&str>,
    compose_override: Option<&[String]>,
    env_files_synced: bool,
    timer: &mut ShipTimer,
) -> Result<bool> {
    // The checkpoint is configuration, not shipping.
    let checkpoint = pause();
    println!();
    println!("  {} {}", "⏸".yellow(), "Awaiting runtime configuration".bold());
    println!(
        "     {}",
        "Runtime variables (DB passwords, API keys, etc.) are injected when containers start.".dimmed()
    );

    // Upload compose env_file references that can ship automatically; the rest
    // must be placed on the node before containers start. Skipped when the
    // caller already synced (redeploy path syncs before submit).
    if !env_files_synced {
        sync_compose_env_files(client, server, project_id, std::path::Path::new("."), compose_override).await;
    }

    // Best-effort: env already on the server (e.g. a resume) skips the setup choice.
    let mut has_env = print_server_env(client, server, project_id).await;
    let mut manual = false;

    if !has_env {
        let setup_choices = vec![
            "Push from a local .env — LiteBin writes it for me",
            "I'll place the .env on the server myself",
            "Skip — this app needs no runtime env",
        ];
        let selection =
            Select::new().with_prompt("  🔒 Runtime env setup").items(&setup_choices).default(0).interact()?;

        match selection {
            0 => {
                push_runtime_env_file(client, server, project_id).await?;
                has_env = print_server_env(client, server, project_id).await;
            }
            1 => {
                manual = true;
                println!();
                println!("  {} A placeholder env file is already on the node — edit it and come back:", "🔒".dimmed());
                show_env_path(server, project_id, node_id, node_name);
                println!("     {}", "Your changes are picked up when the containers start.".dimmed());
                println!();
            }
            _ => {}
        }
    }

    loop {
        let push_label = if has_env { "Push another env file" } else { "Push a local .env file" };
        let mut choices = vec!["Start containers now".to_string(), push_label.to_string()];
        if manual {
            choices.push("Check what's on the server".to_string());
        }
        choices.push("Pause — start later".to_string());
        let selection = Select::new().with_prompt("Runtime configuration").items(&choices).default(0).interact()?;

        match selection {
            0 => break,
            1 => {
                push_runtime_env_file(client, server, project_id).await?;
                has_env = print_server_env(client, server, project_id).await;
            }
            2 if manual => {
                if !print_server_env(client, server, project_id).await {
                    println!("  {} {}", "!".yellow(), "No variables on the server yet.".dimmed());
                }
            }
            _ => {
                println!();
                println!("  {} {}", "!".yellow(), "Paused — containers were not started.".bold());
                println!("     {}", "Push env later with `l8b env push`, or edit the file on the node:".dimmed());
                show_env_path(server, project_id, node_id, node_name);
                println!("     {}", "Then run `l8b ship` and choose \"Resume deployment\".".dimmed());
                return Ok(false);
            }
        }
    }

    drop(checkpoint);
    let start_started = std::time::Instant::now();
    let start_spinner = spinner("  🚀 {spinner} {msg}");
    start_spinner.set_message("Starting containers...");

    let start_path = format!("/projects/{}/start", project_id);
    if let Err(first_err) = auth::api_post_json(client, server, &start_path, &json!({})).await {
        // Retry once on connection/transport errors (e.g. a stale keep-alive
        // socket closed during the interactive prompt). POST /start is idempotent.
        let is_transport_err = first_err
            .chain()
            .filter_map(|e| e.downcast_ref::<reqwest::Error>())
            .any(|e| e.is_connect() || e.is_request());
        if !is_transport_err {
            return Err(first_err).with_context(|| format!("failed to start staged project '{}'", project_id));
        }
        start_spinner.set_message("Retrying start...");
        auth::api_post_json(client, server, &start_path, &json!({}))
            .await
            .with_context(|| format!("failed to start staged project '{}'", project_id))?;
    }

    start_spinner.set_message("Waiting for deployment...");
    start_spinner.finish_and_clear();
    timer.add_start(start_started.elapsed());

    poll_deploy_status(
        client,
        server,
        project_id,
        "Deploy successful!",
        &format!("Deploy failed for project '{}'", project_id),
        timer,
    )
    .await?;
    Ok(true)
}

/// Redeploy runtime-env checkpoint: keep current (default) or push from a
/// local file. Prints nothing unless you push.
pub(super) async fn maybe_update_runtime_env(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    compose_override: Option<&[String]>,
) -> Result<()> {
    // Re-upload compose env_file references each deploy — small files, and it
    // confirms they're on the node.
    sync_compose_env_files(client, server, project_id, std::path::Path::new("."), compose_override).await;

    let choices = vec!["Skip, no changes to env", "Push from a local .env file"];
    let selection = pausing(|| Select::new().with_prompt("  🔒 Runtime env").items(&choices).default(0).interact())?;
    if selection == 1 {
        // User-driven configuration, not ship work.
        let _pause = pause();
        push_runtime_env_file(client, server, project_id).await?;
    }
    Ok(())
}

pub(super) async fn select_target_node(
    client: &reqwest::Client,
    server: &str,
    existing: Option<&str>,
) -> Result<Option<String>> {
    if let Some(id) = existing {
        return Ok(Some(id.to_string()));
    }

    let mut nodes = auth::fetch_online_nodes(client, server).await;
    match nodes.len() {
        0 => Ok(None),
        1 => Ok(Some(nodes[0].id.clone())),
        _ => {
            nodes.sort_by(|a, b| {
                let a_rec = a.recommended.unwrap_or(false);
                let b_rec = b.recommended.unwrap_or(false);
                b_rec.cmp(&a_rec)
            });
            let items: Vec<String> = nodes
                .iter()
                .map(|n| {
                    let arch = n.architecture.as_deref().unwrap_or("unknown");
                    let rec = if n.recommended == Some(true) { " [recommended]" } else { "" };
                    format!("  {} ({}){} ", n.name, arch, rec)
                })
                .collect();
            let default_idx = nodes.iter().position(|n| n.recommended == Some(true)).unwrap_or(0);
            let idx = pausing(|| {
                Select::new().with_prompt("Select target node").items(&items).default(default_idx).interact()
            })?;
            Ok(Some(nodes[idx].id.clone()))
        }
    }
}

/// Decide how to upload. An explicit flag always wins; in CI the broker auto-decides;
/// interactively, offer direct upload when the chosen node has a public IP.
pub(super) fn resolve_upload_mode(
    nodes: &[auth::NodeInfo],
    node_id: Option<&str>,
    ci_mode: bool,
    flag: crate::upload::UploadMode,
) -> crate::upload::UploadMode {
    use crate::upload::UploadMode;
    if !matches!(flag, UploadMode::Auto) {
        return flag;
    }
    if ci_mode {
        return UploadMode::Auto;
    }
    // The local node runs on the master itself — every upload path goes to the
    // master, so asking "direct or relay?" is meaningless there.
    if node_id == Some("local") {
        return UploadMode::Auto;
    }
    if let Some(id) = node_id
        && let Some(n) = nodes.iter().find(|n| n.id == id)
        && n.public_ip.as_deref().filter(|s| !s.is_empty()).is_some()
    {
        let items = ["Direct to agent (recommended)", "Relay via master"];
        let picked = pausing(|| Select::new().with_prompt("Upload path").items(items).default(0).interact());
        let idx = crate::live::answer_or(picked, 0);
        return if idx == 0 { UploadMode::Direct } else { UploadMode::Relay };
    }
    UploadMode::Auto
}

/// Print the project's server-side runtime env (masked previews). Returns
/// whether any variables are set. Best-effort — failures print nothing.
async fn print_server_env(client: &reqwest::Client, server: &str, project_id: &str) -> bool {
    let Ok(env) = auth::api_get(client, server, &format!("/projects/{project_id}/env")).await else {
        return false;
    };
    let vars = env["vars"].as_array().cloned().unwrap_or_default();
    if vars.is_empty() {
        return false;
    }
    println!("  {} Runtime env on server — {} variable(s):", "⚙".dimmed(), vars.len());
    for v in &vars {
        let key = v["key"].as_str().unwrap_or("?");
        let masked = v["masked"].as_str().unwrap_or("");
        let shown = if masked.is_empty() { "(empty)".dimmed().to_string() } else { masked.yellow().to_string() };
        println!("      {} = {}", key.cyan(), shown);
    }
    println!();
    true
}

/// Pick a local `.env` file (or enter a path) and push it as the project's
/// runtime env (merge). Values are write-only; applies on container start.
async fn push_runtime_env_file(client: &reqwest::Client, server: &str, project_id: &str) -> Result<()> {
    let discovered = super::env::discover_env_files(std::path::Path::new("."), false)?;
    let file: String = if discovered.is_empty() {
        dialoguer::Input::new().with_prompt("Path to env file").interact_text()?
    } else {
        let mut items = discovered.clone();
        items.push("(enter a path manually)".to_string());
        let idx = Select::new().with_prompt("Push which file?").items(&items).default(0).interact()?;
        if idx == discovered.len() {
            dialoguer::Input::new().with_prompt("Path to env file").interact_text()?
        } else {
            discovered[idx].clone()
        }
    };

    let raw = std::fs::read(&file).with_context(|| format!("failed to read {file}"))?;
    let vars: std::collections::HashMap<String, String> = dotenvy::Iter::new(raw.as_slice())
        .filter_map(|item| item.ok())
        .map(|(k, v)| (k.trim().to_string(), v))
        .collect();
    if vars.is_empty() {
        anyhow::bail!("no environment variables found in {file}");
    }

    let resp = crate::auth::api_put_json(
        client,
        server,
        &format!("/projects/{project_id}/env"),
        &serde_json::json!({ "env": vars, "mode": "merge" }),
    )
    .await?;
    let keys = resp["vars"].as_array().map(Vec::len).unwrap_or(0);
    println!("  {} Pushed {keys} variable(s) from {file}.", "✓".green());
    println!("  {}", "They take effect when the containers start.".dimmed());
    Ok(())
}

/// Upload compose `env_file:` references that exist locally as flat files, so
/// they land beside compose.yaml on the node with their real names. `.env` is
/// skipped — it IS the runtime env file. References that can't ship
/// automatically are listed for manual placement on the node.
async fn sync_compose_env_files(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &std::path::Path,
    compose_override: Option<&[String]>,
) {
    let refs = match super::ui::resolve_compose_files(project_dir, compose_override) {
        Some(names) => super::ui::parse_merged_compose_files(project_dir, &names)
            .map(|value| super::ui::collect_env_file_refs(&value))
            .unwrap_or_default(),
        None => Vec::new(),
    };
    if refs.is_empty() {
        return;
    }

    let mut uploads: Vec<(String, Vec<u8>)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for r in refs {
        if r.name == ".env" {
            continue;
        }
        // Validate the name before touching the filesystem — a `../../x` ref
        // must not be read at all, not merely dropped after reading.
        if !litebin_common::compose_env_file::is_flat_env_file_name(&r.name) {
            if r.required {
                pending.push(r.name);
            }
            continue;
        }
        match std::fs::read(project_dir.join(&r.name)) {
            Ok(content) => uploads.push((r.name, content)),
            // `required: false` files are silently skipped when missing —
            // docker compose ignores them too.
            _ if r.required => pending.push(r.name),
            _ => {}
        }
    }

    if !uploads.is_empty() {
        let files: Vec<_> = uploads
            .iter()
            .map(|(name, content)| serde_json::json!({ "name": name, "content": String::from_utf8_lossy(content) }))
            .collect();
        let names: Vec<&str> = uploads.iter().map(|(n, _)| n.as_str()).collect();
        match crate::auth::api_put_json(
            client,
            server,
            &format!("/projects/{project_id}/env-files"),
            &serde_json::json!({ "files": files }),
        )
        .await
        {
            Ok(_) => {
                println!("  {} Uploaded env file(s): {}", "✓".green(), names.join(", ").dimmed());
                println!("  {}", "compose env_file references resolve from these on container start.".dimmed());
            }
            Err(e) => {
                println!(
                    "  {} {}",
                    "!".yellow(),
                    format!("Could not upload env files ({e}); place them on the node manually.").yellow()
                );
                pending.extend(uploads.into_iter().map(|(n, _)| n));
            }
        }
    }

    if !pending.is_empty() {
        println!("  {} {}", "!".yellow(), "compose env_file references need manual placement on the node:".yellow());
        for name in &pending {
            println!("     {} → projects/{project_id}/{name}", name);
        }
        println!("     {}", "Create them there before starting; missing required files fail the start.".dimmed());
    }
}

// ── Server selection for `l8b ship` ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerOption {
    pub label: String,
    pub server: String,
    pub destination: Option<String>,
}

/// Build the consistent server picker list and default index from `l8b.toml` /
/// `l8b.local.toml` and stored logins.
pub(crate) fn build_server_menu(
    merged: &crate::project_config::Merged,
    logged_in: &[String],
) -> (Vec<ServerOption>, usize) {
    let mut options: Vec<ServerOption> = Vec::new();
    let mut default_idx: Option<usize> = None;

    for (name, (dest, _)) in &merged.destinations {
        let server = crate::config::normalize_server(&dest.server);
        let project_hint = dest.project.as_deref().unwrap_or("(new project)");
        if merged.active.as_deref() == Some(name.as_str()) {
            default_idx = Some(options.len());
        }
        options.push(ServerOption {
            label: format!("{name}  {server}  {project_hint}"),
            server,
            destination: Some(name.clone()),
        });
    }

    if let Some(anchor_server) = &merged.server {
        let norm = crate::config::normalize_server(anchor_server);
        if let Some(existing) = options.iter().position(|o| o.server == norm) {
            if default_idx.is_none() {
                default_idx = Some(existing);
            }
        } else {
            let project_hint = merged.project.as_deref().map(|p| format!("  {p}")).unwrap_or_default();
            if default_idx.is_none() {
                default_idx = Some(options.len());
            }
            options.push(ServerOption {
                label: format!("{norm}{project_hint} (from {})", crate::project_config::FILE_NAME),
                server: norm,
                destination: None,
            });
        }
    }

    for srv in logged_in {
        let norm = crate::config::normalize_server(srv);
        if !options.iter().any(|o| o.server == norm) {
            options.push(ServerOption { label: norm.clone(), server: norm, destination: None });
        }
    }

    (options, default_idx.unwrap_or(0))
}

/// Prompt for a server URL, validate it is non-empty, and normalize to https:// by default.
fn prompt_server_url() -> Result<String> {
    let url: String = Input::new()
        .with_prompt("Server URL")
        .validate_with(|s: &String| -> Result<(), &str> {
            if s.trim().is_empty() { Err("Server URL is required") } else { Ok(()) }
        })
        .interact_text()?;
    Ok(crate::config::normalize_server(&url))
}

/// Prompt the user to pick a known server (defaulting to `l8b.toml` / active
/// destination if present) or add a new server.
pub async fn select_server_interactive(dir: &Path) -> Result<String> {
    let merged = crate::project_config::load_merged(dir);
    let logged_in: Vec<String> =
        crate::config::CredentialStore::load().logged_in_servers().into_iter().cloned().collect();
    let (options, default_idx) = build_server_menu(&merged, &logged_in);

    let chosen_server = if options.is_empty() {
        prompt_server_url()?
    } else {
        let mut items: Vec<String> = options.iter().map(|o| o.label.clone()).collect();
        let add_idx = items.len();
        items.push("Add a new server…".to_string());
        let pick = Select::new().with_prompt("Server").items(&items).default(default_idx).interact()?;
        if pick == add_idx {
            prompt_server_url()?
        } else {
            let opt = &options[pick];
            if let Some(dest_name) = &opt.destination {
                let _ = crate::project_config::set_active(dir, dest_name);
            }
            opt.server.clone()
        }
    };

    if !crate::config::CredentialStore::load().is_logged_in(&chosen_server) {
        auth::login_interactive(&chosen_server, "manage").await?;
    }

    Ok(chosen_server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_config::{Destination, Merged, Origin};

    #[test]
    fn server_menu_empty_when_no_toml_and_no_logins() {
        let (opts, def) = build_server_menu(&Merged::default(), &[]);
        assert!(opts.is_empty());
        assert_eq!(def, 0);
    }

    #[test]
    fn server_menu_defaults_to_toml_anchor_and_includes_other_logins() {
        let merged = Merged {
            server: Some("https://toml.example/".into()),
            project: Some("my-app".into()),
            ..Default::default()
        };
        let logged_in = vec!["https://other.example".to_string(), "https://toml.example".to_string()];
        let (opts, def) = build_server_menu(&merged, &logged_in);
        assert_eq!(opts.len(), 2);
        assert_eq!(def, 0);
        assert_eq!(opts[0].server, "https://toml.example");
        assert!(opts[0].label.contains("my-app"));
        assert_eq!(opts[1].server, "https://other.example");
    }

    #[test]
    fn server_menu_defaults_to_active_destination_and_dedups() {
        let mut merged = Merged { active: Some("staging".into()), ..Default::default() };
        merged.destinations.insert(
            "prod".into(),
            (
                Destination { server: "https://prod.example".into(), project: Some("app".into()), node: None },
                Origin::Committed,
            ),
        );
        merged.destinations.insert(
            "staging".into(),
            (Destination { server: "https://stg.example".into(), project: None, node: None }, Origin::Local),
        );
        let logged_in = vec!["https://prod.example".to_string(), "https://extra.example".to_string()];
        let (opts, def) = build_server_menu(&merged, &logged_in);
        assert_eq!(opts.len(), 3);
        assert_eq!(def, 1); // "staging" comes after "prod" in BTreeMap
        assert_eq!(opts[1].destination.as_deref(), Some("staging"));
        assert_eq!(opts[2].server, "https://extra.example");
    }

    #[test]
    fn server_menu_keeps_single_destination_as_selectable_option() {
        let mut merged = Merged::default();
        merged.destinations.insert(
            "prod".into(),
            (
                Destination { server: "https://prod.example".into(), project: Some("app".into()), node: None },
                Origin::Committed,
            ),
        );
        let (opts, def) = build_server_menu(&merged, &[]);
        assert_eq!(opts.len(), 1);
        assert_eq!(def, 0);
        assert_eq!(opts[0].destination.as_deref(), Some("prod"));
    }
}
