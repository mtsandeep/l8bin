//! project_services row upserts for single-service (image) projects.
//!
//! Must list columns explicitly — `INSERT OR REPLACE` deletes the row and
//! resets the import adoption markers, breaking the `imported` chip and undo.

use litebin_common::types::ProjectStatus;
use sqlx::SqlitePool;

/// Seed the staged service row so the project shows its service before the
/// first start (mirrors compose staging). Runtime pointers reset; adoption
/// markers survive.
#[allow(clippy::too_many_arguments)]
pub async fn seed_single_service_row(
    db: &SqlitePool,
    project_id: &str,
    image: &str,
    port: Option<i64>,
    is_public: bool,
    status: ProjectStatus,
    cmd: Option<&str>,
    memory_limit_mb: Option<i64>,
    cpu_limit: Option<f64>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO project_services (project_id, service_name, image, port, is_public, status, cmd, memory_limit_mb, cpu_limit)
         VALUES (?, 'web', ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(project_id, service_name) DO UPDATE SET
             image = excluded.image, port = excluded.port, is_public = excluded.is_public,
             status = excluded.status, cmd = excluded.cmd,
             memory_limit_mb = excluded.memory_limit_mb, cpu_limit = excluded.cpu_limit,
             container_id = NULL, mapped_port = NULL, depends_on = NULL,
             limits_overridden = 0, instance_id = NULL, is_oneshot = 0",
    )
    .bind(project_id)
    .bind(image)
    .bind(port)
    .bind(is_public)
    .bind(status)
    .bind(cmd)
    .bind(memory_limit_mb)
    .bind(cpu_limit)
    .execute(db)
    .await
    .map(|_| ())
}

/// Record the running container on the single `web` service row after start.
#[allow(clippy::too_many_arguments)]
pub async fn record_single_service_running(
    db: &SqlitePool,
    project_id: &str,
    image: &str,
    port: Option<i64>,
    mapped_port: Option<i64>,
    is_public: bool,
    container_id: &str,
    cmd: Option<&str>,
    memory_limit_mb: Option<i64>,
    cpu_limit: Option<f64>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO project_services (project_id, service_name, image, port, mapped_port, is_public, status, container_id, cmd, memory_limit_mb, cpu_limit)
         VALUES (?, 'web', ?, ?, ?, ?, 'running', ?, ?, ?, ?)
         ON CONFLICT(project_id, service_name) DO UPDATE SET
             image = excluded.image, port = excluded.port, mapped_port = excluded.mapped_port,
             is_public = excluded.is_public, status = excluded.status, container_id = excluded.container_id,
             cmd = excluded.cmd, memory_limit_mb = excluded.memory_limit_mb, cpu_limit = excluded.cpu_limit,
             depends_on = NULL, limits_overridden = 0, instance_id = NULL, is_oneshot = 0",
    )
    .bind(project_id)
    .bind(image)
    .bind(port)
    .bind(mapped_port)
    .bind(is_public)
    .bind(container_id)
    .bind(cmd)
    .bind(memory_limit_mb)
    .bind(cpu_limit)
    .execute(db)
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE project_services (
                project_id TEXT NOT NULL,
                service_name TEXT NOT NULL,
                image TEXT NOT NULL,
                port INTEGER,
                cmd TEXT,
                is_public INTEGER NOT NULL DEFAULT 0,
                depends_on TEXT,
                container_id TEXT,
                mapped_port INTEGER,
                memory_limit_mb INTEGER,
                cpu_limit REAL,
                limits_overridden INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'stopped',
                instance_id TEXT,
                is_oneshot INTEGER NOT NULL DEFAULT 0,
                imported_original_name TEXT,
                imported_container_id TEXT,
                PRIMARY KEY(project_id, service_name)
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        db
    }

    async fn markers(db: &SqlitePool, project_id: &str) -> (Option<String>, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT imported_original_name, imported_container_id, container_id \
             FROM project_services WHERE project_id = ? AND service_name = 'web'",
        )
        .bind(project_id)
        .fetch_one(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn staged_seed_preserves_adoption_markers() {
        let db = test_db().await;
        sqlx::query(
            "INSERT INTO project_services (project_id, service_name, image, status, container_id, imported_original_name, imported_container_id)
             VALUES ('demo', 'web', 'old', 'running', 'cid-old', 'original-web', 'cid-old')",
        )
        .execute(&db)
        .await
        .unwrap();

        seed_single_service_row(&db, "demo", "nginx:alpine", Some(80), true, ProjectStatus::Pending, None, None, None)
            .await
            .unwrap();

        let (name, imported_cid, cid) = markers(&db, "demo").await;
        assert_eq!(name.as_deref(), Some("original-web"));
        assert_eq!(imported_cid.as_deref(), Some("cid-old"));
        // Runtime pointers reset for the upcoming start; markers survive.
        assert_eq!(cid, None);
    }

    #[tokio::test]
    async fn running_upsert_preserves_adoption_markers() {
        let db = test_db().await;
        sqlx::query(
            "INSERT INTO project_services (project_id, service_name, image, status, imported_original_name, imported_container_id)
             VALUES ('demo', 'web', 'old', 'stopped', 'original-web', 'cid-old')",
        )
        .execute(&db)
        .await
        .unwrap();

        record_single_service_running(
            &db,
            "demo",
            "nginx:alpine",
            Some(80),
            Some(32768),
            true,
            "cid-new",
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (name, imported_cid, cid) = markers(&db, "demo").await;
        assert_eq!(name.as_deref(), Some("original-web"));
        assert_eq!(imported_cid.as_deref(), Some("cid-old"));
        assert_eq!(cid.as_deref(), Some("cid-new"));
    }
}
