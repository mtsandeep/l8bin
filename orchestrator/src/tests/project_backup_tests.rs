//! Backup-capability token scope and project-backup discovery endpoints.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::{logged_in_server_with_db, login, test_server};

#[tokio::test]
async fn backup_token_is_limited_to_backup_and_export_routes() {
    let (mut server, db) = logged_in_server_with_db("backup-token-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    sqlx::query(
        "INSERT INTO project_volumes (project_id, service_name, volume_name, container_path) VALUES ('app', 'web', 'litebin_app_data', '/data')",
    )
    .execute(&db)
    .await
    .unwrap();

    let resp = server.post("/deploy-tokens").json(&json!({"name": "nightly", "backup": true})).await;
    resp.assert_status(StatusCode::CREATED);
    let body: Value = resp.json();
    assert_eq!(body["token_info"]["backup"], true);
    let token = body["token"].as_str().unwrap().to_string();
    server.clear_cookies();
    let auth = format!("Bearer {token}");

    let resp = server.get("/project-backup/projects").add_header("authorization", auth.clone()).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let project = body["projects"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap();
    assert_eq!(project["runner"], "local");
    let sources = project["sources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s["kind"] == "project_dir"));
    assert!(sources.iter().any(|s| s["kind"] == "volume" && s["name"] == "litebin_app_data"));

    let resp = server.get("/project-backup/nodes").add_header("authorization", auth.clone()).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert!(body["nodes"].as_array().unwrap().iter().any(|n| n["id"] == "local" && n["status"] == "online"));

    // Normal read/manage/admin routes reject the orthogonal backup token.
    server.get("/projects").add_header("authorization", auth.clone()).await.assert_status(StatusCode::FORBIDDEN);
    server.get("/meta").add_header("authorization", auth.clone()).await.assert_status(StatusCode::FORBIDDEN);
    server.get("/settings").add_header("authorization", auth.clone()).await.assert_status(StatusCode::FORBIDDEN);
    server
        .patch("/projects/app/settings")
        .add_header("authorization", auth.clone())
        .json(&json!({"name": "x"}))
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // Backup tokens may poll export job status (route exists, job does not).
    server
        .get("/exports/jobs/not-there")
        .add_header("authorization", auth.clone())
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn non_backup_tokens_cannot_use_project_backup_routes() {
    let (mut server, _db) = logged_in_server_with_db("other-token-owner").await;
    let resp = server.post("/deploy-tokens").json(&json!({"name": "reader", "scope": "read"})).await;
    let token = resp.json::<Value>()["token"].as_str().unwrap().to_string();
    server.clear_cookies();
    server
        .get("/project-backup/projects")
        .add_header("authorization", format!("Bearer {token}"))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn local_runner_is_reported_for_local_node() {
    let (mut server, _db) = logged_in_server_with_db("backup-runner-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    let resp = server.post("/deploy-tokens").json(&json!({"name": "nightly", "backup": true})).await;
    let token = resp.json::<Value>()["token"].as_str().unwrap().to_string();
    server.clear_cookies();
    let resp = server.get("/project-backup/projects").add_header("authorization", format!("Bearer {token}")).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let project = body["projects"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap();
    assert_eq!(project["runner"], "local");
}

#[tokio::test]
async fn local_backup_rejects_non_uploaded_image_refs() {
    let (server, _db) = logged_in_server_with_db("backup-image-ref-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    server
        .post("/project-backup/local/backup")
        .json(&json!({
            "project_id": "app",
            "repository": "rest:http://127.0.0.1:8000/repo",
            "password": "pw",
            "image_refs": ["docker.io/library/redis:7"]
        }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn backup_projects_reports_agent_runner_from_capability_flag() {
    let (mut server, db) = logged_in_server_with_db("runner-capable-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    sqlx::query(
        "INSERT INTO nodes (id, name, host, agent_port, status, fail_count, created_at, updated_at) VALUES ('rn', 'RN', '10.0.0.2', 8443, 'online', 0, 0, 0)",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE projects SET node_id = 'rn' WHERE id = 'app'").execute(&db).await.unwrap();
    let resp = server.post("/deploy-tokens").json(&json!({"name": "nightly", "backup": true})).await;
    let token = resp.json::<Value>()["token"].as_str().unwrap().to_string();
    server.clear_cookies();
    let auth = format!("Bearer {token}");

    let resp = server.get("/project-backup/projects").add_header("authorization", auth.clone()).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let project = body["projects"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap();
    assert_eq!(project["runner"], "legacy");

    sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = 'rn'").execute(&db).await.unwrap();
    let resp = server.get("/project-backup/projects").add_header("authorization", auth).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let project = body["projects"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap();
    assert_eq!(project["runner"], "agent");
}

#[tokio::test]
async fn agent_token_rejects_local_node() {
    let mut server = test_server().await;
    login(&server, "agent-token-owner").await;
    let resp = server.post("/deploy-tokens").json(&json!({"name": "nightly", "backup": true})).await;
    let token = resp.json::<Value>()["token"].as_str().unwrap().to_string();
    server.clear_cookies();
    server
        .post("/project-backup/nodes/local/agent-token")
        .add_header("authorization", format!("Bearer {token}"))
        .json(&json!({"project_ids": ["app"], "ttl_seconds": 900}))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}
