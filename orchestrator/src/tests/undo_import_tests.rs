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

/// A failed remote import whose rollback cannot reach the node must not
/// leave the project stuck in `importing` — that status blocks both undo
/// and start, leaving only destructive delete. The row is marked
/// `degraded` instead, which both guards accept.
#[tokio::test]
async fn failed_remote_import_rollback_marks_project_degraded_not_stuck() {
    // Build the state by hand: the node needs a *registered* client so the
    // import proceeds past the early resolve (rows are written), while every
    // agent call — import, rollback — fails on the closed local port.
    let (state, db) = super::helpers::build_test_state(super::helpers::test_config()).await;
    state.node_clients.insert("remote-dead".into(), std::sync::Arc::new(reqwest::Client::new()));
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO nodes (id, name, host, public_ip, agent_port, status, fail_count, created_at, updated_at) \
         VALUES ('remote-dead', 'dead', '127.0.0.1', '127.0.0.1', 59999, 'online', 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    let app = super::helpers::build_router(state);
    let server = axum_test::TestServer::new_with_config(
        app,
        axum_test::TestServerConfig { save_cookies: true, ..Default::default() },
    );
    super::helpers::login(&server, "undo6").await;

    let project_id = "stuck-app";
    let payload = serde_json::json!({
        "groups": [{
            "project_id": project_id,
            "node_id": "remote-dead",
            "group_key": "demo",
            "deploy_type": "image",
            "compose_file_found": false,
            "env_file_found": false,
            "public_service": "web",
            "setup_routing": false,
            "containers": [{
                "container_id": "cid-1",
                "original_name": "demo-web-1",
                "service_name": "web",
                "image": "nginx:alpine",
                "state": "running",
                "ports": [{ "internal": 80, "external": 8101, "protocol": "tcp" }],
                "volumes": [],
                "suggested_public": true,
                "image_is_local": false,
                "cmd": [],
                "entrypoint": [],
                "recreate_reasons": []
            }]
        }]
    });
    let resp = server.post("/scan/import").json(&payload).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let err = body["errors"][0].as_str().unwrap_or_default().to_string();
    assert!(err.contains("rollback could not reach the node"), "error: {err}");
    assert!(err.contains("degraded"), "error: {err}");

    let status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = ?").bind(project_id).fetch_one(&db).await.unwrap();
    assert_eq!(status, "degraded", "the row must not stay `importing`");

    // Undo must get past the status guard: it fails on the unreachable
    // agent instead of 409-ing with "is importing".
    let undo = server.post(&format!("/projects/{project_id}/undo-import")).await;
    let undo_body: Value = undo.json();
    let undo_err = undo_body["error"].as_str().unwrap_or_default();
    assert!(!undo_err.contains("is importing"), "undo blocked by status guard: {undo_err}");
    assert!(undo_err.contains("agent undo-import failed"), "undo: {undo_err}");

    // The remote-import master copy lands under projects/{id} — drop it.
    let _ = std::fs::remove_dir_all(std::path::PathBuf::from("projects").join(project_id));
}

/// An empty group is rejected upfront with a proper 400 — not after rows,
/// a Docker network, and a "rolled back" error.
#[tokio::test]
async fn empty_container_group_is_rejected_upfront() {
    let (server, db) = logged_in_server_with_db("undo7").await;
    let payload = serde_json::json!({
        "groups": [{
            "project_id": "empty-group",
            "node_id": "local",
            "group_key": "ghost",
            "deploy_type": "image",
            "compose_file_found": false,
            "env_file_found": false,
            "public_service": null,
            "setup_routing": false,
            "containers": []
        }]
    });

    let resp = server.post("/scan/import").json(&payload).await;
    resp.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = resp.json();
    let err = body["errors"][0].as_str().unwrap_or_default();
    assert!(err.contains("no containers"), "error: {err}");

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = 'empty-group'").fetch_one(&db).await.unwrap();
    assert_eq!(count, 0, "nothing may be created for an empty group");
}
