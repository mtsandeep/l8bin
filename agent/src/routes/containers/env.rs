use litebin_common::env_files::{file_hash, snapshot_content_hash};

/// Base directory for all project files on this agent.
pub(crate) fn projects_dir() -> std::path::PathBuf {
    litebin_common::types::projects_dir()
}

/// Ensure the project-specific directory exists and has a placeholder .env if missing.
pub(crate) fn ensure_project_dir_and_env(project_id: &str) {
    litebin_common::env_files::ensure_project_dir_and_env(&projects_dir(), project_id);
}

/// Raw `.env` content; creates the placeholder if missing, empty on IO errors.
pub fn read_env_raw(project_id: &str) -> String {
    ensure_project_dir_and_env(project_id);

    let env_path = projects_dir().join(project_id).join(".env");
    match std::fs::read_to_string(&env_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(project = project_id, error = %e, "failed to read .env");
            String::new()
        }
    }
}

/// Read env vars from `projects/<project_id>/.env` if it exists.
pub fn read_project_env(project_id: &str) -> Vec<String> {
    // First, ensure the directory and placeholder exist
    ensure_project_dir_and_env(project_id);

    let env_path = projects_dir().join(project_id).join(".env");
    tracing::info!(project = project_id, path = %env_path.display(), exists = env_path.exists(), "checking for .env file");

    if !env_path.exists() {
        return Vec::new();
    }

    match dotenvy::from_path_iter(&env_path) {
        Ok(iter) => {
            let vars: Vec<String> = iter.filter_map(|item| item.ok()).map(|(k, v)| format!("{}={}", k, v)).collect();
            tracing::info!(project = project_id, count = vars.len(), "env var(s) loaded from .env");
            vars
        }
        Err(e) => {
            tracing::warn!(project = project_id, path = %env_path.display(), error = %e, "failed to parse .env");
            Vec::new()
        }
    }
}

/// Check if the project .env has changed since the last container creation.
/// Compares .env hash against .env.l8bin snapshot hash (header stripped).
/// A missing snapshot (never started) counts as changed — nothing applied
/// it yet.
pub fn env_has_changed(project_id: &str) -> bool {
    let env_path = projects_dir().join(project_id).join(".env");
    let snapshot_path = projects_dir().join(project_id).join(".env.l8bin");

    let env_hash = file_hash(&env_path);
    // .env.l8bin has a 5-line header (4 comments + blank line) — strip it before hashing
    let snapshot_hash = snapshot_content_hash(&snapshot_path);

    let changed = env_hash != snapshot_hash;
    tracing::info!(
        project = project_id,
        env_hash = env_hash,
        snapshot_hash = snapshot_hash,
        changed = changed,
        "env change check"
    );
    changed
}

/// Recreation guard for an existing container: unlike [env_has_changed], a
/// missing snapshot means "unknown", not "changed" — removing a running
/// container requires a proven diff.
pub fn env_recreate_needed(project_id: &str) -> bool {
    let snapshot_path = projects_dir().join(project_id).join(".env.l8bin");
    snapshot_content_hash(&snapshot_path) != 0 && env_has_changed(project_id)
}

/// Write .env.l8bin snapshot — a copy of the current .env with a header.
/// Called after successfully creating a container with injected env vars.
pub fn write_env_snapshot(project_id: &str) {
    litebin_common::env_files::write_env_snapshot(&projects_dir(), project_id);
}
