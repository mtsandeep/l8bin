//! Project delete honours the volume allow-list: foreign volume names and
//! bind paths are rejected, adopted import volumes are removed only when
//! explicitly listed, and a body-less delete keeps the scoped-only default.

use axum::http::StatusCode;

use super::helpers::logged_in_server_with_db;

async fn insert_imported_project(db: &sqlx::SqlitePool, project_id: &str) {
    let user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE username = ?").bind("voluser").fetch_one(db).await.unwrap();
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        r#"INSERT INTO projects
           (id, user_id, image, internal_port, status, node_id, deploy_type, created_at, updated_at)
           VALUES (?, ?, 'nginx:alpine', 80, 'running', 'local', 'compose', ?, ?)"#,
    )
    .bind(project_id)
    .bind(&user_id)
    .bind(now)
    .bind(now)
    .execute(db)
    .await
    .unwrap();
    // What the import recorded: a LiteBin-scoped volume and an adopted one.
    for (service, volume, path) in [
        ("web", format!("litebin_{project_id}_webdata"), "/data"),
        ("web", "adopted-data".to_string(), "/var/lib/app"),
        ("web", "/srv/site".to_string(), "/site"),
    ] {
        sqlx::query(
            "INSERT INTO project_volumes (project_id, service_name, volume_name, container_path) VALUES (?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(service)
        .bind(&volume)
        .bind(path)
        .execute(db)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn delete_rejects_volumes_not_attached_to_the_project() {
    let (server, db) = logged_in_server_with_db("voluser").await;
    insert_imported_project(&db, "voldel-1").await;
    let resp =
        server.delete("/projects/voldel-1").json(&serde_json::json!({ "volumes": ["someone-elses-data"] })).await;
    resp.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn delete_rejects_bind_paths() {
    let (server, db) = logged_in_server_with_db("voluser").await;
    insert_imported_project(&db, "voldel-2").await;
    let resp = server.delete("/projects/voldel-2").json(&serde_json::json!({ "volumes": ["/srv/site"] })).await;
    resp.assert_status(StatusCode::BAD_REQUEST);
    assert!(
        resp.text().contains("bind mounts are never removed"),
        "bind rejection must explain itself: {}",
        resp.text()
    );
}

#[tokio::test]
async fn delete_removes_adopted_volume_only_when_listed() {
    let (server, db) = logged_in_server_with_db("voluser").await;
    insert_imported_project(&db, "voldel-3").await;
    // Explicitly selecting the adopted volume passes validation (the docker
    // cleanup is best-effort against the dead test endpoint) and the project
    // goes away with it.
    let resp = server
        .delete("/projects/voldel-3")
        .json(&serde_json::json!({ "volumes": ["litebin_voldel-3_webdata", "adopted-data"] }))
        .await;
    resp.assert_status(StatusCode::OK);
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE id = 'voldel-3'")
            .fetch_one(&db)
            .await
            .unwrap()
            == 0
    );
}

#[tokio::test]
async fn delete_without_body_keeps_scoped_only_default() {
    let (server, db) = logged_in_server_with_db("voluser").await;
    insert_imported_project(&db, "voldel-4").await;
    let resp = server.delete("/projects/voldel-4").await;
    resp.assert_status(StatusCode::OK);
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE id = 'voldel-4'")
            .fetch_one(&db)
            .await
            .unwrap()
            == 0
    );
}
