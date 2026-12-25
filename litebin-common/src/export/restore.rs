//! In-place restore engine for an existing project's data.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use futures_util::StreamExt;

use crate::agent_api::ImageRefRepoint;
use crate::docker::{DockerManager, TransferKind};
use crate::export::manifest::{ExportFooter, ExportManifest};
use crate::export::{stream, tree};
use crate::image_layout::write_image_bundle_tar;
use crate::types::{VolumeKind, classify_volume, projects_dir, rescope_volume};

/// Selectable data components for restoring an existing project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreOptions {
    pub include_files: bool,
    pub include_env: bool,
    pub include_volumes: bool,
    pub include_images: bool,
    pub include_config: bool,
}

impl RestoreOptions {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(self.include_files || self.include_volumes || self.include_images || self.include_config) {
            bail!("at least one restore component must be enabled");
        }
        if self.include_env && !self.include_files {
            bail!("include_env requires include_files");
        }
        Ok(())
    }
}

pub struct ProjectDirSwap {
    project_dir: PathBuf,
    backup_dir: Option<PathBuf>,
    installed: bool,
}

impl ProjectDirSwap {
    pub async fn rollback(mut self) -> anyhow::Result<()> {
        if self.installed && tokio::fs::try_exists(&self.project_dir).await.unwrap_or(false) {
            tokio::fs::remove_dir_all(&self.project_dir)
                .await
                .with_context(|| format!("removing restored project dir {}", self.project_dir.display()))?;
        }
        if let Some(backup) = self.backup_dir.take() {
            tokio::fs::rename(&backup, &self.project_dir)
                .await
                .with_context(|| format!("restoring project dir backup {}", backup.display()))?;
        }
        self.installed = false;
        Ok(())
    }

    pub async fn commit(mut self) -> anyhow::Result<()> {
        if let Some(backup) = self.backup_dir.take() {
            tokio::fs::remove_dir_all(&backup)
                .await
                .with_context(|| format!("removing project dir backup {}", backup.display()))?;
        }
        self.installed = false;
        Ok(())
    }
}

struct ConfigFilesSwap {
    backups: Vec<(PathBuf, Option<PathBuf>)>,
    installed: bool,
}

impl ConfigFilesSwap {
    fn rollback(mut self) -> anyhow::Result<()> {
        if self.installed {
            for (path, backup) in self.backups.iter().rev() {
                remove_entry_if_exists(path)?;
                if let Some(backup) = backup {
                    std::fs::rename(backup, path)
                        .with_context(|| format!("restoring project config backup {}", backup.display()))?;
                }
            }
        }
        self.installed = false;
        Ok(())
    }

    fn commit(mut self) {
        for (_, backup) in &self.backups {
            if let Some(backup) = backup {
                let _ = std::fs::remove_file(backup);
            }
        }
        self.installed = false;
    }
}

fn replace_project_config_files(
    projects_dir: &Path,
    project_id: &str,
    new_tree: &Path,
) -> anyhow::Result<ConfigFilesSwap> {
    let project_dir = projects_dir.join(project_id);
    std::fs::create_dir_all(&project_dir)?;
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for name in ["compose.yaml", "metadata.json"] {
        let source = new_tree.join(name);
        if !source.is_file() {
            continue;
        }
        let target = project_dir.join(name);
        let backup = if std::fs::symlink_metadata(&target).is_ok() {
            let backup = projects_dir.join(format!(".l8b-restore-config-{:x}-{name}", rand::random::<u64>()));
            std::fs::rename(&target, &backup)?;
            Some(backup)
        } else {
            None
        };
        if let Err(error) = copy_entry(&source, &target, false, true) {
            let _ = remove_entry_if_exists(&target);
            if let Some(backup) = &backup {
                let _ = std::fs::rename(backup, &target);
            }
            for (prev_target, prev_backup) in backups.iter().rev() {
                let _ = remove_entry_if_exists(prev_target);
                if let Some(prev_backup) = prev_backup {
                    let _ = std::fs::rename(prev_backup, prev_target);
                }
            }
            return Err(error);
        }
        backups.push((target, backup));
    }
    Ok(ConfigFilesSwap { backups, installed: true })
}

struct VolumeBackup {
    target: String,
    backup: Option<String>,
}

/// Replace a project directory with `new_tree`. Live config files are restored
/// only when `include_config` is true; env files follow `include_env`.
pub async fn replace_project_directory(
    projects_dir: &Path,
    project_id: &str,
    new_tree: &Path,
    include_env: bool,
    include_config: bool,
) -> anyhow::Result<ProjectDirSwap> {
    if !new_tree.is_dir() {
        bail!("missing restored project tree {}", new_tree.display());
    }
    let project_dir = projects_dir.join(project_id);
    let backup_dir = projects_dir.join(format!(".l8b-restore-old-{:x}", rand::random::<u64>()));
    let had_old = tokio::fs::try_exists(&project_dir).await.unwrap_or(false);
    if had_old {
        tokio::fs::rename(&project_dir, &backup_dir)
            .await
            .with_context(|| format!("backing up project dir {}", project_dir.display()))?;
    }
    let source = new_tree.to_path_buf();
    let dest = project_dir.clone();
    let backup_for_copy = had_old.then(|| backup_dir.clone());
    let copy_result = tokio::task::spawn_blocking(move || {
        copy_restored_project_tree(&source, &dest, include_env, include_config, backup_for_copy.as_deref())
    })
    .await;
    if let Err(error) = copy_result.map_err(anyhow::Error::from).and_then(|result| result) {
        if tokio::fs::try_exists(&project_dir).await.unwrap_or(false) {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
        }
        if had_old {
            let _ = tokio::fs::rename(&backup_dir, &project_dir).await;
        }
        return Err(error);
    }
    Ok(ProjectDirSwap { project_dir, backup_dir: had_old.then_some(backup_dir), installed: true })
}

/// Restore selected data into a stopped existing project.
pub async fn restore_existing_project(
    docker: &DockerManager,
    extract_root: &Path,
    spool_dir: &Path,
    manifest: &ExportManifest,
    footer: &ExportFooter,
    target_project_id: &str,
    options: RestoreOptions,
) -> anyhow::Result<Vec<ImageRefRepoint>> {
    options.validate()?;
    tokio::fs::create_dir_all(spool_dir).await?;

    let new_tree = extract_root.join(crate::export::staging::PROJECT_DIR);
    if (options.include_files || options.include_config) && !new_tree.is_dir() {
        bail!("bundle is missing the project payload");
    }

    let images_root = extract_root.join(crate::export::staging::IMAGES_DIR);
    let mut image_jobs: Vec<(String, String)> = Vec::new();
    if options.include_images {
        for image in manifest.images.iter().filter(|image| image.included) {
            let Some(digest) = image.manifest_digest.clone().filter(|digest| !digest.is_empty()) else {
                bail!("included image {} has no manifest digest", image.r#ref);
            };
            if !images_root.is_dir() {
                bail!("bundle is missing image payloads");
            }
            image_jobs.push((image.r#ref.clone(), digest));
        }
    }

    let mut volume_jobs: Vec<(String, PathBuf)> = Vec::new();
    if options.include_volumes {
        for payload in footer.payloads.iter().filter(|payload| payload.kind == "volume") {
            let Some(scoped) = payload.name.strip_prefix("volumes/") else {
                bail!("invalid volume payload name '{}'", payload.name);
            };
            let target = rescope_volume(scoped, &manifest.project.id, target_project_id);
            if classify_volume(&target) != VolumeKind::DockerVolume {
                bail!("unsupported volume payload '{scoped}'");
            }
            let Some(dir_rel) = payload.dir.as_deref().filter(|dir| !dir.is_empty()) else {
                bail!("volume payload '{scoped}' has no directory");
            };
            let source = extract_root.join(dir_rel);
            if !source.is_dir() {
                bail!("volume payload directory '{}' is missing", source.display());
            }
            volume_jobs.push((target, source));
        }
    }

    let mut swap: Option<ProjectDirSwap> = None;
    let mut config_swap: Option<ConfigFilesSwap> = None;
    if options.include_files {
        swap = Some(
            replace_project_directory(
                &projects_dir(),
                target_project_id,
                &new_tree,
                options.include_env,
                options.include_config,
            )
            .await?,
        );
    } else if options.include_config {
        config_swap = Some(replace_project_config_files(&projects_dir(), target_project_id, &new_tree)?);
    }

    let mut replaced_volumes: Vec<VolumeBackup> = Vec::new();
    let result: anyhow::Result<Vec<ImageRefRepoint>> = async {
        for (index, (target, source)) in volume_jobs.iter().enumerate() {
            let backup_name = format!("l8b-restore-{:x}-{index}", rand::random::<u64>());
            let volume = replace_one_volume(docker, target, source, &backup_name, spool_dir).await?;
            replaced_volumes.push(volume);
        }

        let mut repoints = Vec::new();
        for (image_ref, digest) in &image_jobs {
            let spool = spool_dir.join(format!("restore-image-{:x}.tar", rand::random::<u64>()));
            write_image_bundle_tar(&images_root, digest, &spool)?;
            let load_result = docker.load_image(stream::file_stream(spool.clone()).boxed()).await;
            let _ = tokio::fs::remove_file(&spool).await;
            let loaded = load_result?;
            let effective = match docker.inspect_image_id(image_ref).await {
                Ok(id) => id,
                Err(_) => loaded
                    .first()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("image load reported no reference for {image_ref}"))?,
            };
            if effective != *image_ref {
                repoints.push(ImageRefRepoint { from: image_ref.clone(), to: effective });
            }
        }
        Ok(repoints)
    }
    .await;

    if let Err(error) = result.as_ref() {
        let mut issues = Vec::new();
        for volume in replaced_volumes.iter().rev() {
            if let Err(rollback_error) = rollback_volume(docker, volume).await {
                issues.push(format!("volume '{}': {rollback_error}", volume.target));
            }
        }
        if let Some(swap) = swap.take()
            && let Err(rollback_error) = swap.rollback().await
        {
            issues.push(format!("project files: {rollback_error}"));
        }
        if let Some(config_swap) = config_swap.take()
            && let Err(rollback_error) = config_swap.rollback()
        {
            issues.push(format!("project config files: {rollback_error}"));
        }
        if issues.is_empty() {
            return Err(anyhow::anyhow!("{error}"));
        }
        return Err(anyhow::anyhow!("{error}; rollback issues: {}", issues.join("; ")));
    }

    for volume in &replaced_volumes {
        if let Some(backup) = &volume.backup
            && let Err(error) = docker.remove_volume(backup).await
        {
            tracing::warn!(volume = %backup, error = %error, "failed to remove restore backup volume");
        }
    }
    if let Some(swap) = swap.take()
        && let Err(error) = swap.commit().await
    {
        tracing::warn!(error = %error, "failed to remove project dir restore backup");
    }
    if let Some(config_swap) = config_swap.take() {
        config_swap.commit();
    }
    result
}

async fn replace_one_volume(
    docker: &DockerManager,
    target: &str,
    source: &Path,
    backup_name: &str,
    spool_dir: &Path,
) -> anyhow::Result<VolumeBackup> {
    let had_old = docker.volume_exists(target).await;
    let mut backup = None;
    if had_old {
        let _ = docker.remove_volume(backup_name).await;
        if let Err(error) = docker.copy_volume(target, backup_name).await {
            let _ = docker.remove_volume(backup_name).await;
            return Err(error).with_context(|| format!("backing up volume '{target}'"));
        }
        backup = Some(backup_name.to_string());
        docker.remove_containers_using_volume(target).await;
        if let Err(error) = docker.remove_volume(target).await {
            let _ = docker.remove_volume(backup_name).await;
            return Err(error).with_context(|| format!("removing volume '{target}' before restore"));
        }
    }
    let spool = spool_dir.join(format!("restore-volume-{:x}.tar", rand::random::<u64>()));
    let import_result = match tree::pack_tree_tar(source, "volume", &spool) {
        Ok(()) => {
            let tar = stream::file_stream(spool.clone()).map(|chunk| chunk.unwrap_or_default());
            docker.transfer_import(&TransferKind::Volume(target.to_string()), docker.projects_host_dir(), tar).await
        }
        Err(error) => Err(error),
    };
    let _ = tokio::fs::remove_file(&spool).await;
    if let Err(error) = import_result {
        let volume = VolumeBackup { target: target.to_string(), backup };
        if let Err(rollback_error) = rollback_volume(docker, &volume).await {
            return Err(anyhow::anyhow!(
                "restoring volume '{target}' failed: {error}; rollback failed: {rollback_error}"
            ));
        }
        return Err(anyhow::anyhow!("restoring volume '{target}' failed: {error}"));
    }
    Ok(VolumeBackup { target: target.to_string(), backup })
}

async fn rollback_volume(docker: &DockerManager, volume: &VolumeBackup) -> anyhow::Result<()> {
    docker.remove_volume(&volume.target).await?;
    let Some(backup) = &volume.backup else {
        return Ok(());
    };
    docker
        .copy_volume(backup, &volume.target)
        .await
        .with_context(|| format!("copying backup volume '{backup}' back to '{}'", volume.target))?;
    docker.remove_volume(backup).await
}

fn copy_restored_project_tree(
    source: &Path,
    dest: &Path,
    include_env: bool,
    include_config: bool,
    backup_dir: Option<&Path>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest)?;
    copy_tree_contents(source, dest, true, include_env)?;
    if let Some(backup) = backup_dir
        && backup.is_dir()
    {
        let names = std::fs::read_dir(backup)?;
        for entry in names.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let is_config = name_str == "compose.yaml" || name_str == "metadata.json";
            let preserve = (is_config && !include_config)
                || (!include_env && name_str.starts_with(".env") && name_str != ".env.l8bin");
            if !preserve {
                continue;
            }
            let src = entry.path();
            let dst = dest.join(&name);
            remove_entry_if_exists(&dst)?;
            copy_entry(&src, &dst, true, true)?;
        }
    }
    Ok(())
}

fn copy_tree_contents(src: &Path, dst: &Path, top_level: bool, include_env: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut entries: Vec<_> = std::fs::read_dir(src)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if top_level && (name_str == ".env.l8bin" || (!include_env && name_str.starts_with(".env"))) {
            continue;
        }
        copy_entry(&entry.path(), &dst.join(&name), false, include_env)?;
    }
    Ok(())
}

fn copy_entry(src: &Path, dst: &Path, top_level: bool, include_env: bool) -> anyhow::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        copy_tree_contents(src, dst, top_level, include_env)?;
        set_permissions(dst, &meta)?;
        return Ok(());
    }
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(dst);
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            bail!("symlink restore is unsupported on this platform");
        }
    }
    if meta.is_file() {
        let mut source = std::fs::File::open(src)?;
        let mut target = std::fs::File::create(dst)?;
        std::io::copy(&mut source, &mut target)?;
        set_permissions(dst, &meta)?;
    }
    Ok(())
}

fn remove_entry_if_exists(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn set_permissions(path: &Path, meta: &std::fs::Metadata) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Err(error) = std::os::unix::fs::chown(path, Some(meta.uid()), Some(meta.gid())) {
            tracing::warn!(path = %path.display(), error = %error, "failed to restore file ownership");
        }
        let mode = meta.permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777))?;
    }
    #[cfg(not(unix))]
    let _ = (path, meta);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("l8b-restore-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn options_require_component_and_env_requires_files() {
        let none = RestoreOptions {
            include_files: false,
            include_env: false,
            include_volumes: false,
            include_images: false,
            include_config: false,
        };
        assert!(none.validate().is_err());
        let env_only = RestoreOptions {
            include_files: false,
            include_env: true,
            include_volumes: true,
            include_images: false,
            include_config: false,
        };
        assert!(env_only.validate().is_err());
        let files = RestoreOptions {
            include_files: true,
            include_env: true,
            include_volumes: false,
            include_images: false,
            include_config: false,
        };
        assert!(files.validate().is_ok());
        let config_only = RestoreOptions {
            include_files: false,
            include_env: false,
            include_volumes: false,
            include_images: false,
            include_config: true,
        };
        assert!(config_only.validate().is_ok());
    }

    #[tokio::test]
    async fn replace_preserves_config_and_can_rollback() {
        let root = tmp();
        let projects = root.join("projects");
        let project = "app";
        write(&projects.join(project).join("compose.yaml"), "current compose");
        write(&projects.join(project).join("metadata.json"), "current metadata");
        write(&projects.join(project).join(".env"), "OLD=1");
        write(&projects.join(project).join(".env.l8bin"), "snapshot");
        write(&projects.join(project).join("data/file.txt"), "old data");
        let new_tree = root.join("new-tree");
        write(&new_tree.join("compose.yaml"), "backup compose");
        write(&new_tree.join("metadata.json"), "backup metadata");
        write(&new_tree.join(".env"), "NEW=1");
        write(&new_tree.join(".env.l8bin"), "snapshot");
        write(&new_tree.join("data/file.txt"), "new data");

        let swap = replace_project_directory(&projects, project, &new_tree, false, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join("compose.yaml")).unwrap(), "current compose");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("metadata.json")).unwrap(), "current metadata");
        assert_eq!(std::fs::read_to_string(projects.join(project).join(".env")).unwrap(), "OLD=1");
        assert!(!projects.join(project).join(".env.l8bin").exists());
        assert_eq!(std::fs::read_to_string(projects.join(project).join("data/file.txt")).unwrap(), "new data");

        swap.rollback().await.unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join(".env")).unwrap(), "OLD=1");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("data/file.txt")).unwrap(), "old data");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn include_env_replaces_env_but_keeps_compose() {
        let root = tmp();
        let projects = root.join("projects");
        let project = "app";
        write(&projects.join(project).join("compose.yaml"), "current compose");
        write(&projects.join(project).join(".env"), "OLD=1");
        let new_tree = root.join("new-tree");
        write(&new_tree.join("compose.yaml"), "backup compose");
        write(&new_tree.join(".env"), "NEW=1");

        let swap = replace_project_directory(&projects, project, &new_tree, true, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join("compose.yaml")).unwrap(), "current compose");
        assert_eq!(std::fs::read_to_string(projects.join(project).join(".env")).unwrap(), "NEW=1");
        swap.commit().await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_only_replaces_config_files_and_keeps_data() {
        let root = tmp();
        let projects = root.join("projects");
        let project = "app";
        write(&projects.join(project).join("compose.yaml"), "current compose");
        write(&projects.join(project).join("metadata.json"), "current metadata");
        write(&projects.join(project).join("data/file.txt"), "old data");
        let new_tree = root.join("new-tree");
        write(&new_tree.join("compose.yaml"), "backup compose");
        write(&new_tree.join("metadata.json"), "backup metadata");
        write(&new_tree.join("data/file.txt"), "new data");

        let swap = replace_project_config_files(&projects, project, &new_tree).unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join("compose.yaml")).unwrap(), "backup compose");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("metadata.json")).unwrap(), "backup metadata");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("data/file.txt")).unwrap(), "old data");

        swap.rollback().unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join("compose.yaml")).unwrap(), "current compose");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("metadata.json")).unwrap(), "current metadata");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn include_config_replaces_compose_and_metadata() {
        let root = tmp();
        let projects = root.join("projects");
        let project = "app";
        write(&projects.join(project).join("compose.yaml"), "current compose");
        write(&projects.join(project).join("metadata.json"), "current metadata");
        let new_tree = root.join("new-tree");
        write(&new_tree.join("compose.yaml"), "backup compose");
        write(&new_tree.join("metadata.json"), "backup metadata");

        let swap = replace_project_directory(&projects, project, &new_tree, true, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(projects.join(project).join("compose.yaml")).unwrap(), "backup compose");
        assert_eq!(std::fs::read_to_string(projects.join(project).join("metadata.json")).unwrap(), "backup metadata");
        swap.commit().await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn missing_old_dir_rolls_back_to_absent() {
        let root = tmp();
        let projects = root.join("projects");
        let new_tree = root.join("new-tree");
        write(&new_tree.join("data.txt"), "new");
        let swap = replace_project_directory(&projects, "app", &new_tree, true, false).await.unwrap();
        assert!(projects.join("app/data.txt").exists());
        swap.rollback().await.unwrap();
        assert!(!projects.join("app").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
