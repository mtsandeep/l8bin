use axum::http::StatusCode;
use serde_json::Value;

use super::helpers::logged_in_server_with_db;

async fn uid(db: &sqlx::SqlitePool, username: &str) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE username = ?").bind(username).fetch_one(db).await.unwrap()
}

async fn insert_project(db: &sqlx::SqlitePool, id: &str, user_id: &str, created_at: i64) {
    sqlx::query(
        "INSERT INTO projects (id, user_id, image, internal_port, status, node_id, created_at, updated_at) \
         VALUES (?, ?, 'nginx:alpine', 80, 'running', 'local', ?, ?)",
    )
    .bind(id)
    .bind(user_id)
    .bind(created_at)
    .bind(created_at)
    .execute(db)
    .await
    .unwrap();
}

async fn insert_service(
    db: &sqlx::SqlitePool,
    project_id: &str,
    service: &str,
    container_id: Option<&str>,
    imported_name: Option<&str>,
    imported_id: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO project_services \
         (project_id, service_name, image, port, is_public, status, container_id, \
          imported_original_name, imported_container_id) \
         VALUES (?, ?, 'nginx:alpine', 80, 1, 'running', ?, ?, ?)",
    )
    .bind(project_id)
    .bind(service)
    .bind(container_id)
    .bind(imported_name)
    .bind(imported_id)
    .execute(db)
    .await
    .unwrap();
}

async fn insert_history(db: &sqlx::SqlitePool, project_id: &str, imported_at: i64, recreated: i64) {
    sqlx::query(
        "INSERT INTO import_history (project_id, node_id, imported_at, recreated_services) VALUES (?, 'local', ?, ?)",
    )
    .bind(project_id)
    .bind(imported_at)
    .bind(recreated)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn undo_of_recreated_group_is_409_not_400() {
    let (server, db) = logged_in_server_with_db("undo1").await;
    let now = chrono::Utc::now().timestamp();
    let user = uid(&db, "undo1").await;
    insert_project(&db, "undo-recreated-1", &user, now).await;
    // Recreated services carry no adoption markers — there is nothing to rename back.
    insert_service(&db, "undo-recreated-1", "watch", Some("c-new"), None, None).await;
    insert_history(&db, "undo-recreated-1", now, 1).await;

    let resp = server.post("/projects/undo-recreated-1/undo-import").await;
    resp.assert_status(StatusCode::CONFLICT);
    let body: Value = resp.json();
    assert!(
        body["error"].as_str().unwrap_or_default().contains("recreated services"),
        "expected the recreate-consent 409, got: {body}"
    );
}

#[tokio::test]
async fn undo_rejects_group_with_an_unadopted_service() {
    let (server, db) = logged_in_server_with_db("undo2").await;
    let now = chrono::Utc::now().timestamp();
    let user = uid(&db, "undo2").await;
    insert_project(&db, "undo-mixed-1", &user, now).await;
    insert_service(&db, "undo-mixed-1", "web", Some("c-web"), Some("orig-web"), Some("c-web")).await;
    insert_service(&db, "undo-mixed-1", "worker", Some("c-worker"), None, None).await;
    insert_history(&db, "undo-mixed-1", now, 0).await;

    let resp = server.post("/projects/undo-mixed-1/undo-import").await;
    resp.assert_status(StatusCode::CONFLICT);
    let body: Value = resp.json();
    assert!(body["error"].as_str().unwrap_or_default().contains("not adopted"), "body: {body}");
}

#[tokio::test]
async fn import_history_undoable_requires_every_service_to_match() {
    let (server, db) = logged_in_server_with_db("undo3").await;
    let now = chrono::Utc::now().timestamp();
    let user = uid(&db, "undo3").await;
    insert_project(&db, "undo-history-1", &user, now).await;
    insert_service(&db, "undo-history-1", "web", Some("c-web"), Some("orig-web"), Some("c-web")).await;
    insert_service(&db, "undo-history-1", "api", Some("c-api-new"), Some("orig-api"), Some("c-api")).await;
    insert_history(&db, "undo-history-1", now, 0).await;

    let entry = |body: &Value| -> Value {
        body.as_array()
            .unwrap()
            .iter()
            .find(|e| e["project_id"] == "undo-history-1")
            .cloned()
            .expect("history entry present")
    };

    let resp = server.get("/scan/imports").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(entry(&body)["undoable"], false);

    sqlx::query("UPDATE project_services SET container_id = 'c-api' WHERE project_id = ? AND service_name = 'api'")
        .bind("undo-history-1")
        .execute(&db)
        .await
        .unwrap();

    let resp = server.get("/scan/imports").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(entry(&body)["undoable"], true);
}

#[tokio::test]
async fn imported_chip_not_inherited_when_project_id_is_reused() {
    let (server, db) = logged_in_server_with_db("undo4").await;
    let now = chrono::Utc::now().timestamp();
    let user = uid(&db, "undo4").await;
    // An import happened long ago and the project was later deleted (history survives).
    insert_history(&db, "undo-reuse-1", now - 1000, 0).await;
    // A brand-new ordinary project reuses the id.
    insert_project(&db, "undo-reuse-1", &user, now).await;
    insert_service(&db, "undo-reuse-1", "web", Some("c-web"), None, None).await;

    let resp = server.get("/projects/undo-reuse-1").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["imported"], false);
    assert_eq!(body["undoable"], false);
}

#[tokio::test]
async fn adopted_project_is_imported_and_undoable() {
    let (server, db) = logged_in_server_with_db("undo5").await;
    let now = chrono::Utc::now().timestamp();
    let user = uid(&db, "undo5").await;
    insert_project(&db, "undo-live-1", &user, now).await;
    insert_service(&db, "undo-live-1", "web", Some("c-web"), Some("orig-web"), Some("c-web")).await;
    insert_history(&db, "undo-live-1", now, 0).await;

    let resp = server.get("/projects/undo-live-1").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["imported"], true);
    assert_eq!(body["undoable"], true);
}
