use anyhow::{Context, Result};
use colored::Colorize;
use std::path::Path;
use std::process::{Command, Stdio};

use super::SavedImage;

pub(super) async fn build_with_docker(
    project_dir: &Path,
    dockerfile: Option<&str>,
    image_tag: &str,
    quiet: bool,
    ci_mode: bool,
    platform: Option<&str>,
) -> Result<SavedImage> {
    if !quiet && !ci_mode {
        println!("Building with Docker...");
    }

    let mut cmd = Command::new("docker");
    cmd.arg("build");
    if let Some(p) = platform {
        cmd.args(["--platform", p]);
    }
    if let Some(df) = dockerfile {
        cmd.args(["-f", df]);
    }
    cmd.args(["--label", "org.opencontainers.image.vendor=LiteBin"]);
    cmd.args(["-t", image_tag, "."]);
    cmd.current_dir(project_dir);

    let spinner = if ci_mode {
        None
    } else if quiet {
        Some(create_build_spinner(image_tag))
    } else {
        None
    };

    if quiet || ci_mode {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let output = cmd.output().context("failed to run docker build. Is Docker installed?")?;

        if !output.status.success() {
            if let Some(s) = &spinner {
                s.finish_and_clear();
            }
            if !ci_mode {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                crate::live::say_err(stdout);
                crate::live::say_err(stderr);
            }
            anyhow::bail!("docker build failed with exit code {:?}", output.status.code());
        }

        if spinner.is_some() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(summary) = parse_docker_summary(&stdout) {
                crate::live::say(format!("  {}", summary));
            }
        }
    } else {
        let status = cmd.status().context("failed to run docker build. Is Docker installed?")?;
        if !status.success() {
            anyhow::bail!("docker build failed with exit code {:?}", status.code());
        }
    }

    let result = save_tar(image_tag)?;
    if let Some(s) = &spinner {
        s.finish_and_clear();
    }
    Ok(result)
}

/// The spinner of the build in progress, so output from a concurrent upload can go above it.
static ACTIVE_SPINNER: std::sync::Mutex<Option<indicatif::WeakProgressBar>> = std::sync::Mutex::new(None);

pub(super) fn register_spinner(spinner: &indicatif::ProgressBar) {
    *ACTIVE_SPINNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(spinner.downgrade());
}

/// Run `print` without garbling the build spinner, if one is showing.
pub(crate) fn print_above_spinner(print: impl FnOnce()) {
    let active = ACTIVE_SPINNER.lock().unwrap_or_else(|e| e.into_inner());
    match active.as_ref().and_then(|s| s.upgrade()).filter(|s| !s.is_finished()) {
        Some(spinner) => spinner.suspend(print),
        None => print(),
    }
}

pub(super) fn create_build_spinner(image_tag: &str) -> indicatif::ProgressBar {
    if crate::live::is_live() {
        return indicatif::ProgressBar::hidden();
    }
    let spinner = indicatif::ProgressBar::new_spinner();
    spinner.set_style(
        indicatif::ProgressStyle::default_spinner()
            .template("  🔨 {spinner} {msg}")
            .unwrap_or_else(|_| indicatif::ProgressStyle::default_spinner()),
    );
    register_spinner(&spinner);
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));
    spinner.set_message(format!("Building {image_tag}..."));
    spinner
}

pub(super) fn check_docker_available() -> Result<()> {
    let output = Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .context("failed to run docker. Is Docker installed?")?;

    if !output.status.success() {
        anyhow::bail!(
            "Docker is not running. On Windows, auto-building requires Docker Desktop.\n\
             \n\
             Start Docker Desktop and try again, or add a Dockerfile to your project."
        );
    }

    Ok(())
}

fn parse_docker_summary(output: &str) -> Option<String> {
    for line in output.lines() {
        if line.contains("Building")
            && line.contains("FINISHED")
            && let Some(start) = line.find("Building ")
        {
            let rest = &line[start + 9..];
            if let Some(end) = rest.find(')') {
                let duration = rest[..end].trim();
                return Some(format!("Built in {}", duration));
            }
        }
    }
    None
}

pub(super) fn save_tar(image_tag: &str) -> Result<SavedImage> {
    let safe_name = image_tag.replace(['/', ':'], "-");
    let tar_path = std::env::temp_dir().join(format!("l8b-{}.tar", safe_name));
    let tar_path_str = tar_path.to_string_lossy().to_string();

    // Use the tag as the image reference — docker save/load preserves tags,
    // and OCI format tars may have a different manifest digest than the local config digest.
    let image_id = image_tag.to_string();

    crate::live::status("Exporting the image");
    let export_started = std::time::Instant::now();
    // docker save → uncompressed tar
    let output = Command::new("docker")
        .args(["save", "-o", &tar_path_str, image_tag])
        .output()
        .context("failed to run docker save")?;

    if !output.status.success() {
        anyhow::bail!("docker save failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    let image_size = std::fs::metadata(&tar_path)?.len();

    // Carve layer/config/manifest assets for the incremental upload path.
    // Neither the full tar nor the layers are compressed here — upload compresses
    // only what the target node actually needs.
    let assets_dir = std::env::temp_dir().join(format!("l8b-{}-assets", safe_name));
    let _ = std::fs::remove_dir_all(&assets_dir);
    let assets = match litebin_common::image_layout::prepare_upload_assets(&tar_path, &assets_dir) {
        Ok(a) => Some(a),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&assets_dir);
            tracing::debug!(error = %e, "layer upload assets unavailable; full tar only");
            None
        }
    };

    Ok(SavedImage {
        path: tar_path.to_string_lossy().to_string(),
        image_id,
        image_size,
        export_time: export_started.elapsed(),
        assets,
    })
}

pub(super) fn ensure_buildkit(quiet: bool, ci_mode: bool) -> Result<String> {
    const BUILDKIT_CONTAINER: &str = "buildkit";
    const BUILDKIT_HOST_DEFAULT: &str = "docker-container://buildkit";

    if let Ok(host) = std::env::var("BUILDKIT_HOST")
        && !host.is_empty()
    {
        return Ok(host);
    }

    let output = Command::new("docker")
        .args(["ps", "--filter", &format!("name={}", BUILDKIT_CONTAINER), "--format", "{{.Names}}"])
        .output()
        .context("failed to check running containers. Is Docker running?")?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().contains(BUILDKIT_CONTAINER) {
            if !quiet && !ci_mode {
                println!("  {} BuildKit is running", "✔".green());
            }
            return Ok(BUILDKIT_HOST_DEFAULT.to_string());
        }
    }

    if !quiet && !ci_mode {
        println!("  🧑 Starting BuildKit...");
    }
    let output = Command::new("docker")
        .args(["run", "--rm", "--privileged", "-d", "--name", BUILDKIT_CONTAINER, "moby/buildkit"])
        .output()
        .context("failed to start BuildKit container. Is Docker running?")?;

    if !output.status.success() {
        anyhow::bail!("failed to start BuildKit. Make sure Docker is running and try again.");
    }

    if !quiet && !ci_mode {
        let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        println!("  {} BuildKit started — {}", "✔".green(), container_id.dimmed());
    }
    Ok(BUILDKIT_HOST_DEFAULT.to_string())
}
