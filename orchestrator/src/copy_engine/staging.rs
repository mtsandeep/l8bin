//! Transient export staging layout. The archive itself is flat (see bundle.rs);
//! staging exists only while the source is being captured and is always removed.

use std::path::{Path, PathBuf};

pub const PROJECT_DIR: &str = "project";
pub const VOLUMES_DIR: &str = "volumes";
pub const IMAGES_DIR: &str = "images";

/// Hidden staging directory inside the exports folder.
pub fn stage_dir(exports_dir: &Path, project_id: &str) -> PathBuf {
    exports_dir.join(format!(".{}.part-{}", project_id, uuid::Uuid::new_v4().simple()))
}
