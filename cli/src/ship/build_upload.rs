use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::HumanBytes;

use crate::auth;
use crate::live::{Board, Row};

use super::env::service_env_files;
use super::public_service::inject_public_label;
use super::ui::{ShipTimer, format_elapsed, start_buildkit_stop};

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

/// Where images go: the server they are uploaded to, or a registry they are pushed to.
pub(super) struct Delivery<'a> {
    pub client: &'a reqwest::Client,
    pub server: &'a str,
    pub project_id: &'a str,
    pub node_id: Option<&'a str>,
    pub mode: crate::upload::UploadMode,
    pub push_reg: Option<&'a crate::commands::build::PushDefault>,
    pub ci_mode: bool,
}

/// What to build for one image.
pub(super) struct ImageJob {
    /// The services that use the image, or the project.
    pub names: String,
    pub shared: bool,
    pub dir: PathBuf,
    pub dockerfile: Option<String>,
    pub image_tag: String,
    pub env: crate::build::BuildEnv,
}

pub(super) async fn build_image(
    row: &Arc<Row>,
    job: ImageJob,
    platform: Option<&str>,
    ci_mode: bool,
) -> Result<BuiltImage> {
    let ImageJob { names, shared, dir, dockerfile, image_tag, env } = job;
    let shared = if shared { "shared image " } else { "" };
    row.step("→".dimmed(), format!("Building {shared}({})", dir.display()));
    row.status("Building");
    let started = std::time::Instant::now();

    // Builds block on docker, so they get their own thread and uploads keep moving.
    let platform = platform.map(str::to_string);
    let tag = image_tag.clone();
    let runtime = tokio::runtime::Handle::current();
    let build_row = row.clone();
    let built = tokio::task::spawn_blocking(move || {
        runtime.block_on(build_row.track(crate::build::build_project(
            &dir,
            dockerfile.as_deref(),
            &tag,
            env,
            ci_mode,
            platform.as_deref(),
        )))
    })
    .await
    .context("build task failed")
    .and_then(|built| built);
    let image = built.inspect_err(|_| row.fail())?;

    let built_in = started.elapsed();
    row.step(
        "✓".green(),
        format!(
            "Built in {}, exported in {} — {}",
            format_elapsed(built_in.saturating_sub(image.export_time)),
            format_elapsed(image.export_time),
            HumanBytes(image.image_size)
        ),
    );
    row.status(format!("Built in {}, waiting to upload", format_elapsed(built_in)));
    Ok(BuiltImage { names, image_tag, image, built_in })
}

/// Upload or push a built image. Returns the image to deploy, the node it landed on
/// and the time it took.
pub(super) async fn deliver_image(
    row: &Arc<Row>,
    built: &BuiltImage,
    to: &Delivery<'_>,
) -> Result<(String, Option<String>, Duration)> {
    let started = std::time::Instant::now();
    let (image_id, node, outcome) = row.track(send_image(row, built, to)).await.inspect_err(|_| row.fail())?;
    let took = started.elapsed();
    let outcome = match outcome {
        Delivered::AlreadyThere => "nothing to upload".to_string(),
        Delivered::Uploaded(bytes) => {
            format!("uploaded {} in {}", HumanBytes(bytes), format_elapsed(took))
        }
        Delivered::Pushed => format!("pushed in {}", format_elapsed(took)),
    };
    let size = HumanBytes(built.image.image_size);
    row.done(format!("{size} · built in {} · {outcome}", format_elapsed(built.built_in)));
    Ok((image_id, node, took))
}

enum Delivered {
    AlreadyThere,
    Uploaded(u64),
    Pushed,
}

async fn send_image(
    row: &Arc<Row>,
    built: &BuiltImage,
    to: &Delivery<'_>,
) -> Result<(String, Option<String>, Delivered)> {
    let started = std::time::Instant::now();
    if let Some(pd) = to.push_reg {
        row.step("↑".dimmed(), format!("Pushing {} to registry", built.image_tag));
        row.status("Pushing to the registry");
        let (user, pass) = pd.credentials();
        let insecure = pd.insecure;
        let tag = built.image_tag.clone();
        let push_row = row.clone();
        tokio::task::spawn_blocking(move || {
            push_row.track_blocking(|| {
                crate::commands::build::push_image_with_latest(&tag, user.as_deref(), pass.as_deref(), insecure)
            })
        })
        .await
        .context("push task failed")??;
        row.step("✓".green(), format!("Pushed in {}", format_elapsed(started.elapsed())));
        return Ok((built.image_tag.clone(), None, Delivered::Pushed));
    }

    let uploaded = crate::upload::upload_image(
        to.client,
        to.server,
        to.project_id,
        Path::new(&built.image.path),
        &built.image.image_id,
        to.node_id,
        to.mode,
        to.ci_mode,
        built.image.assets.as_ref(),
    )
    .await
    .with_context(|| format!("uploading '{}' failed", built.names))?;
    let (text, outcome) = match &uploaded.sent {
        None => ("Already on the server, nothing to upload".to_string(), Delivered::AlreadyThere),
        Some(sent) => {
            let detail = sent.describe().map(|d| format!(" — {d}")).unwrap_or_default();
            (format!("Uploaded in {}{detail}", format_elapsed(started.elapsed())), Delivered::Uploaded(sent.bytes))
        }
    };
    row.step("✓".green(), text);
    Ok((uploaded.image_id, uploaded.node_id, outcome))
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
    live: bool,
    timer: Option<&mut ShipTimer>,
) -> Result<(HashMap<String, String>, Option<String>)> {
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
    let delivery = Delivery { client, server, project_id, node_id, mode, push_reg: push_reg.as_ref(), ci_mode };
    let delivery = &delivery;

    // Services sharing an identical (context, dockerfile) produce the same image;
    // build + upload once per group and share the resulting image ID.
    let groups = group_build_infos(build_infos);
    // Uploads run while later services build, so every line starts with its service.
    let names: Vec<String> = groups.iter().map(|g| group_names(g)).collect();
    let board = Board::open(&names, live);
    let rows = &board;

    let build = |(index, group): (usize, Vec<BuildInfo>)| async move {
        let row = rows.row(index);
        let primary = &group[0];
        // dunce::canonicalize strips Windows' verbatim "\\?\" prefix (which Docker
        // rejects), unlike std::fs::canonicalize. No-op on Unix.
        let dir = dunce::canonicalize(project_dir.join(&primary.build_context))
            .with_context(|| {
                format!("build context '{}' does not exist for service '{}'", primary.build_context, primary.svc_name)
            })
            .inspect_err(|_| row.fail())?;
        let env =
            crate::build::BuildEnv { context_files: service_env_files(&dir), external_files: root_env_paths.to_vec() };
        let image_tag = if let Some(pd) = delivery.push_reg {
            pd.image_tag(&format!("{project_id}-{}", primary.svc_name), &dir)
        } else {
            format!("{}/{}-{}", crate::config::IMAGE_PREFIX, project_id, primary.svc_name)
        };
        let job = ImageJob {
            names: group_names(&group),
            shared: group.len() > 1,
            dir,
            dockerfile: primary.dockerfile.clone(),
            image_tag,
            env,
        };
        let built = build_image(row, job, platform, ci_mode).await?;
        Ok((index, group, built))
    };

    let upload = |(index, group, built): (usize, Vec<BuildInfo>, BuiltImage)| async move {
        let (image_id, node, took) = deliver_image(rows.row(index), &built, delivery).await?;
        let services: Vec<String> = group.into_iter().map(|i| i.svc_name).collect();
        Ok((services, image_id, node, (built.built_in, took)))
    };

    let started = std::time::Instant::now();
    // Images are in Docker's store once built, so BuildKit is no longer needed.
    let stop_buildkit = || start_buildkit_stop(rows.is_live());
    let outcome = build_then_upload(groups.into_iter().enumerate().collect(), build, upload, stop_buildkit).await;
    board.close();
    let uploads = outcome?;
    if let Some(t) = timer {
        let times: Vec<_> = uploads.iter().map(|(.., times)| *times).collect();
        t.add_services(&times, started.elapsed());
    }

    let mut resolved_images = HashMap::new();
    // First concrete node the broker placed an image on; the compose submit pins to it.
    let mut resolved_node: Option<String> = None;
    for (services, image_id, node, _) in uploads {
        resolved_node = resolved_node.or(node);
        resolved_images.extend(services.into_iter().map(|name| (name, image_id.clone())));
    }
    Ok((resolved_images, resolved_node))
}

fn group_names(group: &[BuildInfo]) -> String {
    group.iter().map(|i| i.svc_name.as_str()).collect::<Vec<_>>().join(", ")
}

/// A built image waiting for upload. Dropping it removes its temp files.
pub(super) struct BuiltImage {
    names: String,
    image_tag: String,
    image: crate::build::SavedImage,
    /// Build and export.
    built_in: Duration,
}

impl Drop for BuiltImage {
    fn drop(&mut self) {
        self.image.cleanup();
    }
}

/// Build items one at a time and upload them one at a time, with the two overlapping:
/// the next build starts as soon as the previous one ends, while that one uploads.
/// At most one finished build queues behind the running upload, bounding temp disk use.
///
/// A failed build drops the running upload (a retry resumes it). A failed upload lets
/// the running build finish, so it cleans up after itself, and starts no more.
/// Returns the upload results in order.
async fn build_then_upload<I, B, R, BF, UF>(
    items: Vec<I>,
    build: impl Fn(I) -> BF,
    upload: impl Fn(B) -> UF,
    on_built: impl Fn(),
) -> Result<Vec<R>>
where
    BF: Future<Output = Result<B>>,
    UF: Future<Output = Result<R>>,
{
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let builds = async move {
        let last = items.len().saturating_sub(1);
        for (i, item) in items.into_iter().enumerate() {
            if tx.is_closed() {
                break;
            }
            let built = build(item).await?;
            // Before `send`, which waits while another image is queued.
            if i == last {
                on_built();
            }
            if tx.send(built).await.is_err() {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let uploads = async move {
        let mut done = Vec::new();
        while let Some(built) = rx.recv().await {
            done.push(upload(built).await?);
        }
        Ok::<_, anyhow::Error>(done)
    };
    tokio::pin!(builds, uploads);

    tokio::select! {
        biased;
        built = &mut builds => {
            built?;
            uploads.await
        }
        done = &mut uploads => {
            let built = builds.await;
            let done = done?;
            built?;
            Ok(done)
        }
    }
}

/// Group `BuildInfo`s whose `(build_context, dockerfile)` are identical, preserving
/// first-seen order. Each group yields one image build + upload shared by its members.
fn group_build_infos(build_infos: &[BuildInfo]) -> Vec<Vec<BuildInfo>> {
    let mut keys: Vec<String> = Vec::new();
    let mut groups: Vec<Vec<BuildInfo>> = Vec::new();
    for info in build_infos {
        let key = format!("{}::{}", info.build_context, info.dockerfile.as_deref().unwrap_or(""));
        if let Some(idx) = keys.iter().position(|k| *k == key) {
            groups[idx].push(info.clone());
        } else {
            keys.push(key);
            groups.push(vec![info.clone()]);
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
    auto_stop_enabled: Option<bool>,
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
    if let Some(auto_stop) = auto_stop_enabled {
        form = form.text("auto_stop_enabled", auto_stop.to_string());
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
    live: bool,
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
        live,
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
    use super::{BuildInfo, build_then_upload, group_build_infos};
    use std::sync::Mutex;
    use std::time::Duration;

    const TICK: Duration = Duration::from_millis(100);

    /// Submit a compose deploy to a one-shot server and return the request it got.
    async fn submitted_form(auto_stop: Option<bool>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let request = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut sock, _) = listener.accept().unwrap();
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            // The closing boundary of the form is the only one that ends in `--`.
            while !got.ends_with(b"--\r\n") {
                let n = sock.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
            String::from_utf8_lossy(&got).into_owned()
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let yaml = "services: {}".to_string();
        super::submit_compose(
            &client,
            &server,
            "p",
            "compose.yaml",
            yaml,
            false,
            &[],
            None,
            false,
            false,
            &[],
            &[],
            false,
            false,
            auto_stop,
        )
        .await
        .unwrap();
        request.join().unwrap()
    }

    #[tokio::test]
    async fn compose_deploy_sends_auto_stop_only_when_asked() {
        let form = submitted_form(Some(false)).await;
        assert!(form.contains("name=\"auto_stop_enabled\"\r\n\r\nfalse\r\n"), "{form}");
        assert!(!submitted_form(None).await.contains("auto_stop_enabled"), "a redeploy keeps the stored setting");
    }

    #[tokio::test(start_paused = true)]
    async fn next_build_starts_while_previous_uploads() {
        let log = Mutex::new(Vec::new());
        let started = tokio::time::Instant::now();
        let note =
            |what: &str, i: u32| log.lock().unwrap().push(format!("{what}{i}@{}", started.elapsed().as_millis()));
        let note = &note;

        let done = build_then_upload(
            vec![1, 2, 3],
            |i| async move {
                note("build", i);
                tokio::time::sleep(TICK).await;
                Ok(i)
            },
            |i| async move {
                note("upload", i);
                tokio::time::sleep(TICK * 5 / 2).await;
                Ok(i)
            },
            || note("built", 0),
        )
        .await
        .unwrap();

        assert_eq!(done, vec![1, 2, 3]);
        assert_eq!(
            *log.lock().unwrap(),
            ["build1@0", "build2@100", "upload1@100", "build3@200", "built0@300", "upload2@350", "upload3@600"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_upload_finishes_running_build_and_starts_no_more() {
        let built = Mutex::new(Vec::new());
        let built_ref = &built;
        let err = build_then_upload(
            vec![1, 2, 3],
            |i| async move {
                tokio::time::sleep(TICK).await;
                built_ref.lock().unwrap().push(i);
                Ok(i)
            },
            |i| async move { if i == 1 { anyhow::bail!("upload {i} failed") } else { Ok(i) } },
            || {},
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "upload 1 failed");
        assert_eq!(*built.lock().unwrap(), [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_build_does_not_wait_for_the_running_upload() {
        let started = tokio::time::Instant::now();
        let err = build_then_upload(
            vec![1, 2],
            |i| async move {
                tokio::time::sleep(TICK).await;
                if i == 2 { anyhow::bail!("build {i} failed") } else { Ok(i) }
            },
            |i| async move {
                tokio::time::sleep(TICK * 50).await;
                Ok(i)
            },
            || {},
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "build 2 failed");
        assert_eq!(started.elapsed(), TICK * 2);
    }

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
