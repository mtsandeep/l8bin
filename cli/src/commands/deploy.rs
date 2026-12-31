use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use litebin_common::types::ProjectStatus;

use serde::Serialize;

use crate::auth;
use crate::build;
use crate::ci::CiMode;
use crate::config;
use crate::deploy as deploy_cmd;
use crate::https;
use crate::out::Out;
use crate::project_config;
use crate::ship;
use crate::status;
use crate::upload;

#[derive(Serialize)]
struct DeployOutcome {
    project_id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// ready, pending, dns or failed. Absent when there is no HTTPS to set up.
    #[serde(skip_serializing_if = "Option::is_none")]
    https: Option<&'static str>,
    background: bool,
    duration_secs: u64,
}

/// Report a finished (or still-in-progress) deploy: JSON payload in --json mode,
/// human lines otherwise. `deploying` after the poll timeout is not an error —
/// agents read the `status` field.
#[allow(clippy::too_many_arguments)]
async fn finish_deploy(
    client: &reqwest::Client,
    server: &str,
    out: &Out,
    project: &str,
    final_status: Option<ProjectStatus>,
    url: Option<String>,
    background: bool,
    started: std::time::Instant,
    https_max: std::time::Duration,
) -> Result<()> {
    let duration = started.elapsed().as_secs();
    let status_label = match final_status {
        Some(ProjectStatus::Error) => {
            return Err(crate::out::fail(
                format!("deploy failed for project '{project}'"),
                format!("check deploy logs: l8b status --project {project}"),
            ));
        }
        Some(ProjectStatus::Running | ProjectStatus::Completed) => "running",
        Some(ProjectStatus::Stopped) => "stopped",
        Some(ProjectStatus::Unconfigured) => "staged",
        _ => "deploying",
    };
    let https = if status_label == "running" && url.is_some() && !background {
        https::wait(client, server, project, https_max, out.json).await
    } else {
        None
    };

    out.ok(&DeployOutcome {
        project_id: project.to_string(),
        status: status_label.to_string(),
        url: url.clone(),
        https: https.as_ref().map(https::Https::label),
        background,
        duration_secs: duration,
    });

    match status_label {
        "running" => match (&url, background) {
            (Some(u), false) => {
                out.note(&format!("Deployed! {u}"));
                for line in https.iter().flat_map(https::Https::lines) {
                    out.note(&line);
                }
            }
            _ => out.note("Deployed! No managed URL (background project)."),
        },
        "stopped" => out.note("Deployed, but the project is now stopped."),
        _ => {
            out.note("Deployment is still in progress.");
            out.note(&format!("Run {} to check status.", format!("l8b status --project {project}").cyan()));
        }
    }
    Ok(())
}

/// Docker platform string for the current host.
fn host_platform() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "linux/arm64",
        _ => "linux/amd64",
    }
}

/// Log target vs. host platform so cross-arch builds are visible in CI logs.
fn announce_platform(platform: Option<&str>, node: Option<&str>) {
    let host = host_platform();
    match platform {
        Some(p) => {
            let on_node = node.map(|n| format!(" on node '{n}'")).unwrap_or_default();
            if p == host {
                eprintln!("  target: {p}{on_node} (native build)");
            } else {
                eprintln!("  target: {p}{on_node} — building on {host} (cross-arch)");
            }
        }
        None => {
            eprintln!("  warning: target architecture unknown — building for {host}; the image may not run on the node")
        }
    }
}

/// Resolve target platform from `GET /projects/{id}` when it agrees with `--node`.
fn platform_from_project(
    project: Option<&serde_json::Value>,
    effective_node: Option<&str>,
) -> Option<(String, Option<String>)> {
    let project = project?;
    let arch = project.get("target_architecture").and_then(|v| v.as_str())?;
    let target_node = project.get("target_node").and_then(|v| v.as_str());
    let agrees = match (target_node, effective_node) {
        (_, None) => true,
        (Some(target), Some(wanted)) => target == wanted,
        (None, Some(_)) => false,
    };
    agrees.then(|| (ship::platform_for_arch(arch), target_node.map(str::to_string)))
}

/// Resolve target platform from the project response, falling back to `/nodes`.
async fn resolve_target_platform(
    client: &reqwest::Client,
    server: &str,
    project: Option<&serde_json::Value>,
    effective_node: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(target) = platform_from_project(project, effective_node) {
        return (Some(target.0), target.1);
    }
    let nodes = auth::fetch_online_nodes(client, server).await;
    (ship::resolve_platform(&nodes, effective_node), effective_node.map(str::to_string))
}

pub(crate) struct DeployArgs {
    pub project: String,
    pub port: Option<u16>,
    pub background: bool,
    pub path: PathBuf,
    pub node: Option<String>,
    pub dockerfile: Option<String>,
    pub cmd: Option<String>,
    pub memory: Option<i64>,
    pub cpu: Option<f64>,
    pub no_auto_stop: bool,
    pub secret: Vec<PathBuf>,
    pub no_env: bool,
    pub env_file: Option<PathBuf>,
    pub compose: bool,
    pub compose_file: Vec<String>,
    pub service: Vec<String>,
    pub grant_capability: Vec<String>,
    pub defer_capability: Vec<String>,
    pub strip_host_ports: bool,
    pub upload: upload::UploadMode,
    pub image: Option<String>,
    pub build: bool,
    pub pull: bool,
}

pub(crate) async fn run(
    args: DeployArgs,
    server_flag: Option<&str>,
    token_flag: Option<&str>,
    ci_mode: &CiMode,
    out: &Out,
) -> Result<()> {
    let started = std::time::Instant::now();
    let DeployArgs {
        project,
        port,
        background,
        path,
        node,
        dockerfile,
        cmd,
        memory,
        cpu,
        no_auto_stop,
        secret,
        no_env,
        env_file,
        compose,
        compose_file,
        service,
        grant_capability,
        defer_capability,
        strip_host_ports,
        upload,
        image,
        build,
        pull,
    } = args;

    let env_source = ship::EnvSource::from_flags(secret, no_env);

    if !config::is_valid_slug(&project) {
        bail!("Project name must only contain lowercase letters, numbers, and hyphens");
    }

    let cfg = config::CliConfig::load(server_flag, token_flag);
    let target = auth::resolve_target(&cfg, &path)?;
    let client = target.client;
    let server = target.server;

    // Resolve effective node: project's sticky node_id takes precedence over --node flag
    let existing_project = auth::api_get(&client, &server, &format!("/projects/{}", project)).await.ok();
    let dest_node = project_config::resolve_stored_node_for_server(&path, &server);
    let effective_node = if let Some(proj_json) = existing_project.as_ref() {
        let existing_node = proj_json.get("node_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        if let Some(pinned) = existing_node
            && node.is_some()
            && Some(pinned) != node.as_deref()
        {
            eprintln!("  Note: --node ignored, project is pinned to node '{}'", pinned);
        }
        existing_node.or(node.as_deref()).or(dest_node.as_deref()).map(|s| s.to_string())
    } else {
        node.clone().or(dest_node)
    };
    let effective_background = background
        || existing_project
            .as_ref()
            .and_then(|project| project.get("is_background"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

    // Check for compose file (auto-detect or forced via --compose)
    for name in compose_file.iter().filter(|s| !s.is_empty()) {
        if !path.join(name).exists() {
            bail!("compose file '{name}' not found in {}", path.display());
        }
    }
    let detected_compose =
        ship::resolve_compose_files(&path, (!compose_file.is_empty()).then_some(compose_file.as_slice()));
    if compose || detected_compose.is_some() {
        // Reached only when --compose was passed and no compose file was
        // found; with compose == false the outer condition guarantees Some.
        let Some(compose_name) = detected_compose else {
            bail!("--compose flag specified but no compose file found in {}", path.display());
        };

        let target_services = if service.is_empty() { None } else { Some(service) };

        // Runtime env must land before the deploy's auto-start. An existing
        // project gets the push up front; a fresh one has no project row to
        // receive it yet, so the deploy stages (no start) and the env push
        // and start happen after — same for every credential type.
        let mut env_pushed_early = false;
        let mut stage_for_env = false;
        if let Some(ref env_path) = env_file {
            if existing_project.is_some() {
                apply_env_file(&client, &server, &project, Some(env_path), out).await?;
                env_pushed_early = true;
            } else {
                stage_for_env = true;
            }
        }

        // Resolve target platform from the node the deploy will land on.
        let (platform, platform_node) =
            resolve_target_platform(&client, &server, existing_project.as_ref(), effective_node.as_deref()).await;
        announce_platform(platform.as_deref(), platform_node.as_deref().or(effective_node.as_deref()));

        let outcome = ship::deploy_compose_noninteractive(
            &client,
            &server,
            &project,
            &path,
            &compose_name,
            true,
            ship::ComposeDeployOpts {
                target_services,
                node_id: effective_node.clone(),
                grant_capabilities: grant_capability,
                defer_capabilities: defer_capability,
                strip_host_ports,
                is_background: effective_background,
                upload,
                env_source,
                stage_only: stage_for_env,
                force_build: build,
                force_pull: pull,
                auto_stop_enabled: if no_auto_stop { Some(false) } else { None },
            },
            platform.as_deref(),
        )
        .await?;

        // Remember which project this directory deploys to.
        if project_config::record_deploy(&path, &project, effective_node.as_deref(), Some(&server))? {
            out.note("Wrote l8b.toml — future deploys reuse this project automatically.");
        }

        if outcome.deferred_capabilities.is_empty() {
            // Staged above: push env, then start.
            if stage_for_env {
                apply_env_file(&client, &server, &project, env_file.as_ref(), out).await?;
                auth::api_post_json(&client, &server, &format!("/projects/{project}/start"), &serde_json::json!({}))
                    .await?;
            }
            // Poll for completion (2 min timeout, non-interactive)
            let final_status = status::poll_project_status(&client, &server, &project, 120, out.json).await?;
            let url = if effective_background {
                None
            } else {
                Some(auth::project_public_url(&client, &server, &project).await)
            };
            finish_deploy(
                &client,
                &server,
                out,
                &project,
                final_status,
                url,
                effective_background,
                started,
                https::WAIT_MAX,
            )
            .await?;
        } else {
            // Deferred: the deploy staged synchronously — nothing to poll.
            out.note(&format!(
                "Staged without granting: {}. Grant them (Settings → Capabilities), then start the project.",
                outcome.deferred_capabilities.join(", ")
            ));
            finish_deploy(
                &client,
                &server,
                out,
                &project,
                Some(ProjectStatus::Unconfigured),
                None,
                effective_background,
                started,
                https::WAIT_MAX,
            )
            .await?;
            // Staged without granting: the start stays blocked, but the env
            // can land now so the grant-then-start flow sees it.
            if !env_pushed_early {
                apply_env_file(&client, &server, &project, env_file.as_ref(), out).await?;
            }
        }
    } else {
        // Port is first-deploy only; redeploys keep the stored one. No flag and
        // no stored port: detect from the Dockerfile EXPOSE, never assume 3000.
        let effective_port = if effective_background || port.is_some() {
            port
        } else if existing_project
            .as_ref()
            .and_then(|p| p.get("public_stats"))
            .and_then(|s| s.get("port"))
            .and_then(|v| v.as_u64())
            .is_some()
        {
            None
        } else {
            match detect_first_exposed_port(&path, dockerfile.as_deref(), ci_mode) {
                Some(p) => Some(p),
                // Fail before the build — the server would reject it anyway.
                None => bail!(
                    "no app port detected — pass --port (or set the workflow `port:` input, or add `EXPOSE <port>` to the Dockerfile)"
                ),
            }
        };

        let (image_id, effective_node, built_tar) = if let Some(image_ref) = image {
            (image_ref, effective_node, None)
        } else {
            let push_reg = if matches!(upload, upload::UploadMode::Auto) {
                super::build::fetch_push_default(&client, &server).await
            } else {
                None
            };
            let image_tag = if let Some(ref pd) = push_reg {
                pd.image_tag(&project, &path)
            } else {
                format!("{}/{}:latest", config::IMAGE_PREFIX, project)
            };

            // Resolve target platform from the node the deploy will land on.
            let (platform, platform_node) =
                resolve_target_platform(&client, &server, existing_project.as_ref(), effective_node.as_deref()).await;
            // Fail fast rather than building for the runner's arch.
            let Some(platform) = platform else {
                return Err(crate::out::fail(
                    "cannot determine the target node architecture",
                    "the server did not report it and /nodes is not readable with a project-scoped deploy token \
                     — upgrade the server, re-link the repo, or deploy with a session login",
                ));
            };
            announce_platform(Some(&platform), platform_node.as_deref().or(effective_node.as_deref()));

            let env_files = ship::resolve_env_files(&path, &env_source, false, ci_mode.enabled)?;
            let build_env = build::BuildEnv { context_files: env_files, external_files: Vec::new() };
            if !effective_background {
                https::begin(&client, &server, &project, effective_node.as_deref());
            }
            let built = build::build_project(
                &path,
                dockerfile.as_deref(),
                &image_tag,
                build_env,
                ci_mode.enabled,
                Some(platform.as_str()),
            )
            .await?;

            if let Some(ref pd) = push_reg {
                let (user, pass) = pd.credentials();
                ci_mode.println(&format!("Pushing {image_tag} to registry..."));
                super::build::push_image_with_latest(&image_tag, user.as_deref(), pass.as_deref(), pd.insecure)?;
                (image_tag, effective_node, Some(built.path))
            } else {
                ci_mode.println("Uploading image...");
                let uploaded = upload::upload_image(
                    &client,
                    &server,
                    &project,
                    std::path::Path::new(&built.path),
                    &built.image_id,
                    effective_node.as_deref(),
                    upload,
                    ci_mode.enabled,
                    built.assets.as_ref(),
                )
                .await?;
                ci_mode.println(&match &uploaded.sent {
                    None => format!("  {} Image already on the target node — nothing to upload", "✓".green()),
                    Some(sent) => {
                        let detail = sent.describe().map(|d| format!(" — {d}")).unwrap_or_default();
                        format!("  {} Upload complete{detail}", "✓".green())
                    }
                });
                // Echo the broker's node so the deploy lands where the image did.
                (uploaded.image_id, uploaded.node_id.or(effective_node), Some(built.path))
            }
        };

        ci_mode.println("Deploying...");
        let response = deploy_cmd::deploy_or_redeploy(
            &client,
            &server,
            &project,
            &image_id,
            effective_port,
            effective_background,
            effective_node.as_deref(),
            cmd.as_deref(),
            memory,
            cpu,
            if no_auto_stop { Some(false) } else { None },
            &grant_capability,
            pull,
        )
        .await?;

        // Remember which project this directory deploys to.
        if project_config::record_deploy(&path, &project, effective_node.as_deref(), Some(&server))? {
            out.note("Wrote l8b.toml — future deploys reuse this project automatically.");
        }

        // The env push still restarts the app below, so don't hold it up.
        let https_max = if env_file.is_some() { std::time::Duration::ZERO } else { https::WAIT_MAX };
        if response.status == ProjectStatus::Deploying {
            // Poll for completion (2 min timeout, non-interactive)
            let final_status = status::poll_project_status(&client, &server, &project, 120, out.json).await?;
            let url = if effective_background {
                None
            } else {
                Some(auth::project_public_url_with(&client, &server, &project, response.custom_domain.as_deref()).await)
            };
            finish_deploy(&client, &server, out, &project, final_status, url, effective_background, started, https_max)
                .await?;
            apply_env_file(&client, &server, &project, env_file.as_ref(), out).await?;
        } else {
            let final_status = Some(response.status);
            let url = if effective_background {
                None
            } else {
                Some(auth::project_public_url_with(&client, &server, &project, response.custom_domain.as_deref()).await)
            };
            finish_deploy(&client, &server, out, &project, final_status, url, effective_background, started, https_max)
                .await?;
            apply_env_file(&client, &server, &project, env_file.as_ref(), out).await?;
        }

        // Clean up
        if let Some(tar_path) = built_tar {
            let _ = std::fs::remove_file(&tar_path);
        }
    }

    Ok(())
}

/// First `EXPOSE` port from the build context's Dockerfile, logged when found.
fn detect_first_exposed_port(path: &Path, dockerfile: Option<&str>, ci_mode: &CiMode) -> Option<u16> {
    let name = dockerfile.unwrap_or("Dockerfile");
    let content = std::fs::read_to_string(path.join(name)).ok()?;
    let first = litebin_common::types::detect_exposed_ports(&content).first().copied()?;
    ci_mode.println(&format!("Detected app port {first} from {name} EXPOSE"));
    Some(first)
}

/// Push `--env-file` after a deploy (merge); recreate to apply when running.
async fn apply_env_file(
    client: &reqwest::Client,
    server: &str,
    project: &str,
    env_file: Option<&PathBuf>,
    out: &Out,
) -> Result<()> {
    let Some(path) = env_file else { return Ok(()) };
    let raw = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let vars: std::collections::HashMap<String, String> = dotenvy::Iter::new(raw.as_slice())
        .filter_map(|item| item.ok())
        .map(|(k, v)| (k.trim().to_string(), v))
        .collect();
    if vars.is_empty() {
        anyhow::bail!("no environment variables found in {}", path.display());
    }

    let count = vars.len();
    let resp = crate::auth::api_put_json(
        client,
        server,
        &format!("/projects/{project}/env"),
        &serde_json::json!({ "env": vars, "mode": "merge" }),
    )
    .await
    .with_context(|| format!("failed to push env from {}", path.display()))?;
    out.note(&format!("Pushed {count} runtime variable(s) from {}.", path.display()));
    let _ = resp;

    // Apply now when the deploy already reached running.
    let stats = crate::auth::api_get(client, server, &format!("/projects/{project}/stats")).await?;
    if stats["status"].as_str() == Some("running") {
        out.note("Recreating to apply environment…");
        crate::auth::api_post_json(client, server, &format!("/projects/{project}/recreate"), &serde_json::json!({}))
            .await?;
        let final_status = crate::status::poll_project_status(client, server, project, 120, out.json).await?;
        if matches!(final_status, Some(ProjectStatus::Running | ProjectStatus::Completed)) {
            out.note("Environment applied — project is running.");
        } else {
            anyhow::bail!(crate::out::fail(
                "environment pushed but recreate did not reach running",
                format!("check status: l8b status --project {project}")
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::platform_from_project;
    use serde_json::json;

    #[test]
    fn platform_from_project_uses_server_target() {
        let p = json!({"target_node": "vps", "target_architecture": "aarch64"});
        assert_eq!(platform_from_project(Some(&p), None).map(|(p, _)| p).as_deref(), Some("linux/arm64"));
        assert_eq!(platform_from_project(Some(&p), Some("vps")).map(|(p, _)| p).as_deref(), Some("linux/arm64"));
    }

    #[test]
    fn platform_from_project_defers_to_nodes_on_node_override() {
        let p = json!({"target_node": "vps", "target_architecture": "aarch64"});
        assert!(platform_from_project(Some(&p), Some("other")).is_none());
    }

    #[test]
    fn platform_from_project_needs_an_architecture() {
        let p = json!({"target_node": "vps", "target_architecture": null});
        assert!(platform_from_project(Some(&p), None).is_none());
        assert!(platform_from_project(None, None).is_none());
    }
}
