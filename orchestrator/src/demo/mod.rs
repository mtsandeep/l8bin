//! Per-project public demos (docs/topics/demo-mode.md). `shared` serves
//! all visitors from one instance; `session` gives each visitor a private
//! clone with a hard TTL. Instances are real projects (`demo_parent_id`, off
//! the main grid); the parent is a pure spec template.

pub mod baseline;
pub mod clone;
pub mod gatekeeper;
pub mod janitor;
pub mod reset;
pub mod telemetry;

use sqlx::FromRow;

use crate::AppState;
use crate::copy_engine::NodeRef;

#[derive(Debug, Clone, serde::Serialize, FromRow, utoipa::ToSchema)]
pub struct DemoConfig {
    pub project_id: String,
    pub mode: String,
    pub max_instances: i64,
    pub session_ttl_minutes: i64,
    pub prewarm: i64,
    pub reset_interval_minutes: Option<i64>,
    pub banner_text: String,
    pub bar_enabled: bool,
    pub last_reset_at: Option<i64>,
    pub baseline_captured_at: Option<i64>,
    pub edit_instance_id: Option<String>,
    pub shared_instance_id: Option<String>,
    pub updated_at: i64,
}

/// Load a project's demo config; None when demo mode is off.
pub async fn get_config(db: &sqlx::SqlitePool, project_id: &str) -> anyhow::Result<Option<DemoConfig>> {
    Ok(sqlx::query_as::<_, DemoConfig>("SELECT * FROM demo_config WHERE project_id = ?")
        .bind(project_id)
        .fetch_optional(db)
        .await?)
}

/// The parent's node as a copy-engine NodeRef.
pub fn parent_node(project: &litebin_common::types::Project) -> NodeRef {
    match project.node_id.as_deref() {
        Some(id) if id != "local" => NodeRef::Agent(id.to_string()),
        _ => NodeRef::Local,
    }
}

static SEED_LOCKS: std::sync::LazyLock<dashmap::DashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>> =
    std::sync::LazyLock::new(dashmap::DashMap::new);

/// One payload per parent at a time (concurrent local tar streams into the
/// same daemon can deadlock), and never a clone or reset during a capture.
pub async fn seed_lock(parent_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    SEED_LOCKS.entry(parent_id.to_string()).or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))).clone()
}

async fn instance_exists(state: &AppState, parent_id: &str, instance_id: &str) -> bool {
    sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ? AND demo_parent_id = ?")
        .bind(instance_id)
        .bind(parent_id)
        .fetch_one(&state.db)
        .await
        .unwrap_or(0)
        > 0
}

/// Create the edit instance (always) and shared (shared mode) if missing;
/// idempotent, safe every tick.
pub async fn ensure_instances(
    state: &AppState,
    config: &mut DemoConfig,
    parent: &litebin_common::types::Project,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let baseline = baseline::load(state, &parent.id).await.ok();

    let edit_present = match config.edit_instance_id.as_deref() {
        Some(id) => instance_exists(state, &parent.id, id).await,
        None => false,
    };
    if !edit_present {
        let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(4).collect();
        let id = clone::create_instance(
            state,
            parent,
            clone::CloneOpts {
                start: true,
                baseline: baseline.clone(),
                requested_id: Some(format!("{}-l8b-edit-{suffix}", parent.id)),
            },
        )
        .await?;
        sqlx::query("UPDATE demo_config SET edit_instance_id = ?, updated_at = ? WHERE project_id = ?")
            .bind(&id)
            .bind(now)
            .bind(&parent.id)
            .execute(&state.db)
            .await?;
        config.edit_instance_id = Some(id);
        tracing::info!(project = %parent.id, "demo: edit instance created");
    }

    let want_shared = config.mode == "shared";
    let shared_present = match config.shared_instance_id.as_deref() {
        Some(id) => instance_exists(state, &parent.id, id).await,
        None => false,
    };
    if want_shared && !shared_present {
        let id = clone::create_instance(
            state,
            parent,
            clone::CloneOpts { start: true, baseline, requested_id: Some(format!("{}-l8b-shared", parent.id)) },
        )
        .await?;
        sqlx::query("UPDATE demo_config SET shared_instance_id = ?, updated_at = ? WHERE project_id = ?")
            .bind(&id)
            .bind(now)
            .bind(&parent.id)
            .execute(&state.db)
            .await?;
        config.shared_instance_id = Some(id);
        tracing::info!(project = %parent.id, "demo: shared instance created");
    }

    Ok(())
}

/// Whether the project is in a state a reset/clone must not interrupt.
pub fn mid_operation(status: &litebin_common::types::ProjectStatus) -> bool {
    use litebin_common::types::ProjectStatus as S;
    matches!(status, S::Deploying | S::Starting | S::Migrating | S::Exporting | S::Stopping | S::Importing)
}

/// Delete via the normal project path. Boxed: delete_project, teardown_all
/// and this fn form an async cycle at the type level.
pub fn teardown_instance(
    state: &AppState,
    project_id: &str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let state = state.clone();
    let project_id = project_id.to_string();
    Box::pin(async move {
        if let Err(error) = crate::routes::manage::handlers::delete_project(
            axum::extract::State(state),
            axum::extract::Path(project_id.clone()),
            axum::body::Bytes::new(),
        )
        .await
        {
            tracing::warn!(project = project_id, status = %error.status(), error = %error, "demo: instance teardown failed");
        }
    })
}

/// Delete all demo state (sessions, instances, snapshot, config); no-op if
/// never enabled. Used by disable and parent deletion (FK ordering).
pub async fn teardown_all(state: &AppState, parent: &litebin_common::types::Project) {
    let config = get_config(&state.db, &parent.id).await.ok().flatten();
    teardown_heavy(state, &parent.id, config).await;
}

/// Fast disable: config deleted inline (instant toggle), cleanup in the
/// background; the orphan sweep is the safety net.
pub async fn disable(state: &AppState, parent_id: &str) {
    let config = get_config(&state.db, parent_id).await.ok().flatten();
    let _ = sqlx::query("DELETE FROM demo_config WHERE project_id = ?").bind(parent_id).execute(&state.db).await;
    let state_bg = state.clone();
    let id = parent_id.to_string();
    tokio::spawn(async move {
        teardown_heavy(&state_bg, &id, config).await;
    });
}

/// Sessions → snapshot → edit/shared → every remaining child.
async fn teardown_heavy(state: &AppState, parent_id: &str, config: Option<DemoConfig>) {
    if let Some(config) = config {
        let _ =
            sqlx::query("UPDATE demo_sessions SET status = 'ended' WHERE parent_project_id = ? AND status = 'active'")
                .bind(parent_id)
                .execute(&state.db)
                .await;
        if let Ok(Some(parent)) =
            sqlx::query_as::<_, litebin_common::types::Project>("SELECT * FROM projects WHERE id = ?")
                .bind(parent_id)
                .fetch_optional(&state.db)
                .await
        {
            let _ = baseline::remove(state, &parent).await;
        }
        for id in [config.edit_instance_id.as_ref(), config.shared_instance_id.as_ref()].into_iter().flatten() {
            teardown_instance(state, id).await;
        }
    }
    // Sweep every remaining child — pool strays and racing-janitor orphans.
    let leftovers: Vec<String> = sqlx::query_scalar("SELECT id FROM projects WHERE demo_parent_id = ?")
        .bind(parent_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
    for id in leftovers {
        teardown_instance(state, &id).await;
    }
}
