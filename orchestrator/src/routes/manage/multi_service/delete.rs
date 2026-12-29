use crate::AppState;

// ── Delete services ──────────────────────────────────────────────────────────

/// Remove all service containers, the per-project network, and the given
/// volumes for a multi-service project. The volume list is the caller's
/// validated allow-list (scoped by default, adopted only when explicitly
/// selected) — this must not fetch its own rows or adopted volumes would be
/// destroyed with the project.
/// Called from `delete_project`.
pub async fn delete_all_services(state: &AppState, project_id: &str, volumes: &[String]) {
    let _ = state.docker.cleanup_project_resources(project_id, volumes).await;
}
