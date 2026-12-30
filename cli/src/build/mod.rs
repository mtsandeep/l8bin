mod context;
mod detect;
mod dockerbuild;
mod railpack;
mod secrets;

use std::path::Path;

use anyhow::Result;

pub use context::cleanup_build_artifacts;
pub(crate) use context::gitignored_dirs;
pub use detect::{ProjectInfo, detect_project};
pub(crate) use dockerbuild::print_above_spinner;

/// Docker bind-mount source for `project_dir`: absolute, forward slashes —
/// a relative `-v` source parses as a named volume, blanking the build context.
pub(crate) fn docker_host_path(dir: &Path) -> String {
    let abs = dunce::canonicalize(dir).or_else(|_| std::path::absolute(dir)).unwrap_or_else(|_| dir.to_path_buf());
    abs.to_string_lossy().replace('\\', "/")
}

use context::BuildContextGuard;
use dockerbuild::build_with_docker;
use railpack::{build_with_railpack_docker, build_with_railpack_native};

/// Result of building a Docker image.
pub struct SavedImage {
    pub path: String,
    /// Tag the image was saved under (the whole-tar path resolves the id from it).
    pub image_id: String,
    pub image_size: u64,
    /// Time spent exporting and hashing the image after the build itself.
    pub export_time: std::time::Duration,
    /// Incremental-upload assets carved from the save tar; `None` = full-tar only.
    pub assets: Option<litebin_common::image_layout::UploadAssets>,
}

impl SavedImage {
    /// Remove the temp files (full tar + upload assets).
    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(assets) = &self.assets {
            assets.cleanup();
        }
    }
}

/// Build-time env selection for one image build.
pub struct BuildEnv {
    /// .env* files inside the build context dir. Dockerfile builds re-include
    /// them via the generated ignore file's negations; Railpack builds parse them for secrets.
    pub context_files: Vec<std::path::PathBuf>,
    /// Env files outside the context (multi-service root .env files). Consumed
    /// only by Railpack builds — a Docker build context cannot include them.
    pub external_files: Vec<std::path::PathBuf>,
}

/// Detect build strategy and produce a Docker image tar file.
/// When `ci_mode` is true, build logs are suppressed to prevent secret leakage.
pub async fn build_project(
    project_dir: &Path,
    dockerfile: Option<&str>,
    image_tag: &str,
    env: BuildEnv,
    ci_mode: bool,
    platform: Option<&str>,
) -> Result<SavedImage> {
    build_project_inner(project_dir, dockerfile, image_tag, env, true, ci_mode, platform).await
}

async fn build_project_inner(
    project_dir: &Path,
    dockerfile: Option<&str>,
    image_tag: &str,
    env: BuildEnv,
    quiet: bool,
    ci_mode: bool,
    platform: Option<&str>,
) -> Result<SavedImage> {
    if let Some(p) = platform {
        ensure_cross_arch_support(p);
    }

    let has_dockerfile =
        if let Some(df) = dockerfile { project_dir.join(df).exists() } else { project_dir.join("Dockerfile").exists() };

    if has_dockerfile {
        // Generated ignore file makes selected env files part of the context; cleaned up on drop
        let _ctx_guard =
            BuildContextGuard::new(project_dir, dockerfile.unwrap_or("Dockerfile"), &env.context_files, ci_mode)?;
        build_with_docker(project_dir, dockerfile, image_tag, quiet, ci_mode, platform).await
    } else {
        // Railpack builds take env as native build secrets — no context files needed
        let (env_pairs, skipped) = secrets::railpack_env_pairs(&env.external_files, &env.context_files)?;
        secrets::warn_skipped(&skipped, ci_mode);

        if cfg!(target_os = "windows") {
            dockerbuild::check_docker_available()?;
            build_with_railpack_docker(project_dir, image_tag, &env_pairs, quiet, ci_mode, platform).await
        } else {
            build_with_railpack_native(project_dir, image_tag, &env_pairs, quiet, ci_mode, platform).await
        }
    }
}

/// Register QEMU binfmt handlers on GitHub Actions when cross-building.
fn ensure_cross_arch_support(platform: &str) {
    let target = platform.rsplit('/').next().unwrap_or(platform);
    let host = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => return,
    };
    if target == host || !std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true") {
        return;
    }
    eprintln!("  cross-building {platform} on linux/{host}: registering QEMU emulation…");
    let registered = std::process::Command::new("docker")
        .args(["run", "--privileged", "--rm", "tonistiigi/binfmt", "--install", target])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if registered {
        eprintln!("  emulation ready for {target} (running in QEMU emulator — not a native {target} runner)");
    } else {
        eprintln!(
            "  warning: could not register {target} emulation — if the build fails with \
             'exec format error', re-link the project so the workflow uses a native {target} runner"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docker_host_path_is_absolute_with_forward_slashes() {
        let p = docker_host_path(Path::new("landing"));
        assert!(Path::new(&p).is_absolute(), "got {p}");
        assert!(!p.contains('\\'), "got {p}");
    }
}
