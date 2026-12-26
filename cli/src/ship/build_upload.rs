use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::HumanBytes;

use crate::auth;

use super::env::service_env_files;
use super::public_service::inject_public_label;
use super::ui::{ShipTimer, start_buildkit_stop};

#[derive(Clone)]
pub(super) struct BuildInfo {
    pub svc_name: String,
    pub build_context: String,
    pub dockerfile: Option<String>,
}

pub(super) fn collect_build_infos(compose: &serde_yaml::Value, force_build: bool) -> Vec<BuildInfo> {
    let mut build_infos = Vec::new();
    let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
        return build_infos;
    };

    for (svc_name, svc_config) in services {
        let Some(build) = svc_config.get("build") else {
            continue;
        };
        if !force_build && svc_config.get("image").is_some() {
            continue;
        }
        let name = svc_name.as_str().unwrap_or_default().to_string();
        let (ctx, dockerfile) = if let Some(build_map) = build.as_mapping() {
            let context = build_map.get("context").and_then(|c| c.as_str()).unwrap_or(&name).to_string();
            let df = build_map.get("dockerfile").and_then(|d| d.as_str()).map(|s| s.to_string());
            (context, df)
        } else {
            (build.as_str().unwrap_or(&name).to_string(), None)
        };
        build_infos.push(BuildInfo { svc_name: name, build_context: ctx, dockerfile });
    }
    build_infos
}

/// Service names that define both `build:` and `image:`.
pub(super) fn services_with_build_and_image(compose: &serde_yaml::Value) -> Vec<String> {
    let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
        return Vec::new();
    };
    services
        .iter()
        .filter(|(_, cfg)| cfg.get("build").is_some() && cfg.get("image").is_some())
        .filter_map(|(name, _)| name.as_str().map(str::to_string))
        .collect()
}

pub(super) fn rewrite_compose_images(
    compose: &serde_yaml::Value,
    resolved_images: &HashMap<String, String>,
) -> Result<String> {
    let mut resolved_compose = compose.clone();
    if let Some(services_map) = resolved_compose.get_mut("services").and_then(|s| s.as_mapping_mut()) {
        for entry in services_map.iter_mut() {
            let svc_name = entry.0.as_str().unwrap_or_default().to_string();
            if let Some(image_id) = resolved_images.get(&svc_name)
                && let Some(svc_map) = entry.1.as_mapping_mut()
            {
                svc_map.remove("build");
                svc_map.insert(
                    serde_yaml::Value::String("image".to_string()),
                    serde_yaml::Value::String(image_id.clone()),
                );
            }
        }
    }
    Ok(serde_yaml::to_string(&resolved_compose)?)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_and_upload_services(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &Path,
    build_infos: &[BuildInfo],
    root_env_paths: &[PathBuf],
    node_id: Option<&str>,
    platform: Option<&str>,
    mode: crate::upload::UploadMode,
    ci_mode: bool,
    mut timer: Option<&mut ShipTimer>,
) -> Result<(HashMap<String, String>, Option<String>)> {
    let mut resolved_images = HashMap::new();
    // First concrete node the broker placed an image on; the compose submit pins to it.
    let mut resolved_node: Option<String> = None;

    // Fail fast when target arch is unknown (project tokens cannot read /nodes).
    if platform.is_none() && !build_infos.is_empty() {
        return Err(crate::out::fail(
            "cannot determine the target node architecture",
            "the server did not report it and /nodes is not readable with a project-scoped deploy token \
             — upgrade the server, re-link the repo, or deploy with a session login",
        ));
    }

    let push_reg = if matches!(mode, crate::upload::UploadMode::Auto) {
        crate::commands::build::fetch_push_default(client, server).await
    } else {
        None
    };

    // Services sharing an identical (context, dockerfile) produce the same image;
    // build + upload once per group and share the resulting image ID.
    let groups = group_build_infos(build_infos);
    let group_count = groups.len();
    for (idx, group) in groups.into_iter().enumerate() {
        let primary = &group[0];
        // dunce::canonicalize strips Windows' verbatim "\\?\" prefix (which Docker
        // rejects), unlike std::fs::canonicalize. No-op on Unix.
        let svc_dir = dunce::canonicalize(project_dir.join(&primary.build_context)).with_context(|| {
            format!("build context '{}' does not exist for service '{}'", primary.build_context, primary.svc_name)
        })?;

        let build_env = crate::build::BuildEnv {
            context_files: service_env_files(&svc_dir),
            external_files: root_env_paths.to_vec(),
        };
        let image_tag = if let Some(ref pd) = push_reg {
            pd.image_tag(&format!("{project_id}-{}", primary.svc_name), &svc_dir)
        } else {
            format!("{}/{}-{}", crate::config::IMAGE_PREFIX, project_id, primary.svc_name)
        };
        let names: Vec<&str> = group.iter().map(|g| g.svc_name.as_str()).collect();
        let label =
            if group.len() > 1 { format!("{} (shared image)", names.join(", ")) } else { primary.svc_name.clone() };
        println!("    {} {} ({})", "→".dimmed(), label.cyan(), svc_dir.display());

        let build_started = std::time::Instant::now();
        let saved_image = crate::build::build_project(
            &svc_dir,
            primary.dockerfile.as_deref(),
            &image_tag,
            build_env,
            ci_mode,
            platform,
        )
        .await?;
        if let Some(t) = timer.as_deref_mut() {
            t.add_build(build_started.elapsed());
        }
        println!("    {} {} — {}", "  ✓".green(), names.join(", "), HumanBytes(saved_image.image_size));
        // Image is in Docker's store, so BuildKit is no longer needed.
        if idx + 1 == group_count {
            start_buildkit_stop();
        }

        let upload_started = std::time::Instant::now();
        let resolved_id = if let Some(ref pd) = push_reg {
            let (user, pass) = pd.credentials();
            println!("    {} Pushing {} to registry...", "→".dimmed(), image_tag.cyan());
            crate::commands::build::push_image_with_latest(&image_tag, user.as_deref(), pass.as_deref(), pd.insecure)?;
            image_tag
        } else {
            let uploaded = crate::upload::upload_image(
                client,
                server,
                project_id,
                Path::new(&saved_image.path),
                &saved_image.image_id,
                node_id,
                mode,
                ci_mode,
                saved_image.assets.as_ref(),
            )
            .await?;
            resolved_node = resolved_node.or(uploaded.node_id);
            uploaded.image_id
        };
        if let Some(t) = timer.as_deref_mut() {
            t.add_upload(upload_started.elapsed());
        }
        saved_image.cleanup();

        for info in &group {
            resolved_images.insert(info.svc_name.clone(), resolved_id.clone());
        }
    }

    Ok((resolved_images, resolved_node))
}

/// Group `BuildInfo`s whose `(build_context, dockerfile)` are identical, preserving
/// first-seen order. Each group yields one image build + upload shared by its members.
fn group_build_infos(build_infos: &[BuildInfo]) -> Vec<Vec<&BuildInfo>> {
    let mut keys: Vec<String> = Vec::new();
    let mut groups: Vec<Vec<&BuildInfo>> = Vec::new();
    for info in build_infos {
        let key = format!("{}::{}", info.build_context, info.dockerfile.as_deref().unwrap_or(""));
        if let Some(idx) = keys.iter().position(|k| *k == key) {
            groups[idx].push(info);
        } else {
            keys.push(key);
            groups.push(vec![info]);
        }
    }
    groups
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn submit_compose(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    compose_name: &str,
    resolved_yaml: String,
    is_partial_build: bool,
    build_infos: &[BuildInfo],
    node_id: Option<&str>,
    stage_only: bool,
    is_background: bool,
    grant_capabilities: &[String],
    defer_capabilities: &[String],
    strip_host_ports: bool,
    force_pull: bool,
) -> Result<serde_json::Value> {
    let mut form = reqwest::multipart::Form::new()
        .text("project_id", project_id.to_string())
        .text("is_background", is_background.to_string())
        .part(
            "compose",
            reqwest::multipart::Part::bytes(resolved_yaml.into_bytes())
                .file_name(compose_name.to_string())
                .mime_str("text/yaml")?,
        );
    if is_partial_build {
        let target_list: Vec<&str> = build_infos.iter().map(|b| b.svc_name.as_str()).collect();
        form = form.text("target_services", target_list.join(","));
    }
    if let Some(nid) = node_id {
        form = form.text("node_id", nid.to_string());
    }
    if stage_only {
        form = form.text("stage_only", "true");
    }
    if !grant_capabilities.is_empty() {
        form = form.text("grant_capabilities", grant_capabilities.join(","));
    }
    if !defer_capabilities.is_empty() {
        form = form.text("defer_capabilities", defer_capabilities.join(","));
    }
    if strip_host_ports {
        form = form.text("strip_host_ports", "true");
    }
    if force_pull {
        form = form.text("force_pull", "true");
    }

    auth::api_post_multipart(client, server, "/deploy/compose", form).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_compose_deployment(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    project_dir: &Path,
    compose: &serde_yaml::Value,
    build_infos: &[BuildInfo],
    selected_public: Option<&str>,
    root_env_paths: &[PathBuf],
    node_id: Option<&str>,
    platform: Option<&str>,
    mode: crate::upload::UploadMode,
    ci_mode: bool,
    timer: Option<&mut ShipTimer>,
) -> Result<(String, Option<String>)> {
    let (resolved_images, resolved_node) = build_and_upload_services(
        client,
        server,
        project_id,
        project_dir,
        build_infos,
        root_env_paths,
        node_id,
        platform,
        mode,
        ci_mode,
        timer,
    )
    .await?;

    let mut resolved_yaml = rewrite_compose_images(compose, &resolved_images)?;
    if let Some(service_name) = selected_public {
        resolved_yaml = inject_public_label(&resolved_yaml, service_name)?;
    }
    Ok((resolved_yaml, resolved_node))
}

#[cfg(test)]
mod tests {
    use super::{BuildInfo, group_build_infos};

    fn info(name: &str, ctx: &str, df: Option<&str>) -> BuildInfo {
        BuildInfo { svc_name: name.to_string(), build_context: ctx.to_string(), dockerfile: df.map(str::to_string) }
    }

    #[test]
    fn groups_identical_context_and_dockerfile() {
        let infos = vec![
            info("a", ".", Some("Dockerfile.init")),
            info("b", ".", Some("Dockerfile.init")),
            info("c", ".", Some("Dockerfile")),
            info("d", ".", Some("Dockerfile.init")),
            info("e", "web", Some("Dockerfile")),
        ];
        let groups = group_build_infos(&infos);

        // names that ended up sharing each group, in first-seen order
        let grouped: Vec<Vec<&str>> = groups.iter().map(|g| g.iter().map(|i| i.svc_name.as_str()).collect()).collect();
        assert_eq!(grouped, vec![vec!["a", "b", "d"], vec!["c"], vec!["e"]]);
    }
}
