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

fn direct_import_manifest(id: &str) -> Value {
    json!({
        "format": "litebin.export",
        "version": 4,
        "created_at": 1,
        "source": { "master_version": "test", "node_id": "local", "architecture": null },
        "project": {
            "id": id,
            "name": "Direct",
            "description": null,
            "is_background": false,
            "image": "nginx:old",
            "internal_port": 80,
            "cmd": null,
            "memory_limit_mb": null,
            "cpu_limit": null,
            "auto_stop_enabled": true,
            "auto_stop_timeout_mins": 15,
            "auto_start_enabled": false,
            "allow_raw_ports": false,
            "allow_docker_access": false,
            "volumes": null,
            "deploy_type": "image",
            "custom_domain": null
        },
        "services": [{
            "service_name": "web",
            "image": "nginx:old",
            "port": 80,
            "cmd": null,
            "is_public": true,
            "depends_on": null,
            "memory_limit_mb": null,
            "cpu_limit": null,
            "is_oneshot": false
        }],
        "volumes": [{
            "scoped_name": format!("litebin_{id}_data"),
            "service_name": "web",
            "container_path": "/data"
        }],
        "images": [],
        "routes": [],
        "capabilities": [],
        "payloads": [],
        "flags": { "include_env": true, "include_volumes": true, "include_images": true }
    })
}

async fn seed_direct_agent_node(db: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO nodes (id, name, host, agent_port, status, fail_count, created_at, updated_at) \
         VALUES ('rn', 'RN', '127.0.0.1', 1, 'online', 0, 0, 0)",
    )
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn direct_import_prepare_creates_pending_agent_project() {
    let (server, db) = logged_in_server_with_db("direct-prepare-owner").await;
    seed_direct_agent_node(&db).await;
    let resp = server
        .post("/project-backup/imports/prepare")
        .json(&json!({
            "manifest": direct_import_manifest("src"),
            "target_node_id": "rn",
            "new_id": "copy"
        }))
        .await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["project_id"], "copy");
    assert_eq!(body["old_project_id"], "src");
    assert_eq!(body["target_node_id"], "rn");
    let row: (String, Option<String>, String) =
        sqlx::query_as("SELECT name, node_id, status FROM projects WHERE id = 'copy'").fetch_one(&db).await.unwrap();
    assert_eq!(row.0, "Direct");
    assert_eq!(row.1.as_deref(), Some("rn"));
    assert_eq!(row.2, "importing");
    let volume: Option<String> =
        sqlx::query_scalar("SELECT volume_name FROM project_volumes WHERE project_id = 'copy'")
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(volume.as_deref(), Some("litebin_copy_data"));
    let service_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_services WHERE project_id = 'copy'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(service_count, 1);
}

#[tokio::test]
async fn direct_import_prepare_rejects_local_target() {
    let (server, _db) = logged_in_server_with_db("direct-prepare-local-owner").await;
    server
        .post("/project-backup/imports/prepare")
        .json(&json!({
            "manifest": direct_import_manifest("src"),
            "target_node_id": "local"
        }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn direct_import_finalize_repoints_images_and_marks_stopped() {
    let (server, db) = logged_in_server_with_db("direct-finalize-owner").await;
    seed_direct_agent_node(&db).await;
    server
        .post("/project-backup/imports/prepare")
        .json(&json!({
            "manifest": direct_import_manifest("src"),
            "target_node_id": "rn",
            "new_id": "copy"
        }))
        .await
        .assert_status(StatusCode::OK);
    let resp = server
        .post("/project-backup/imports/copy/finalize")
        .json(&json!({
            "start_after": false,
            "image_repoints": [{ "from": "nginx:old", "to": "nginx:new" }]
        }))
        .await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["status"], "stopped");
    let project_image: Option<String> =
        sqlx::query_scalar("SELECT image FROM projects WHERE id = 'copy'").fetch_one(&db).await.unwrap();
    assert_eq!(project_image.as_deref(), Some("nginx:new"));
    let service_image: Option<String> =
        sqlx::query_scalar("SELECT image FROM project_services WHERE project_id = 'copy'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(service_image.as_deref(), Some("nginx:new"));
    let project_status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = 'copy'").fetch_one(&db).await.unwrap();
    assert_eq!(project_status, "stopped");
}

#[tokio::test]
async fn direct_import_fail_marks_error() {
    let (server, db) = logged_in_server_with_db("direct-fail-owner").await;
    seed_direct_agent_node(&db).await;
    server
        .post("/project-backup/imports/prepare")
        .json(&json!({
            "manifest": direct_import_manifest("src"),
            "target_node_id": "rn",
            "new_id": "copy"
        }))
        .await
        .assert_status(StatusCode::OK);
    let resp = server.post("/project-backup/imports/copy/fail").json(&json!({ "error": "boom" })).await;
    resp.assert_status(StatusCode::OK);
    let status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = 'copy'").fetch_one(&db).await.unwrap();
    assert_eq!(status, "error");
}

#[tokio::test]
async fn restore_existing_local_rejects_missing_bundle_and_bad_options() {
    let (server, db) = logged_in_server_with_db("restore-local-validation-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    sqlx::query("UPDATE projects SET status = 'stopped' WHERE id = 'app'").execute(&db).await.unwrap();
    server
        .post("/project-backup/projects/app/restore")
        .json(&json!({
            "file": "missing.l8b.tar.gz",
            "include_files": false,
            "include_env": true
        }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    server
        .post("/project-backup/projects/app/restore")
        .json(&json!({ "file": "../missing.l8b.tar.gz" }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn restore_existing_prepare_rejects_local_and_mismatched_projects() {
    let (server, db) = logged_in_server_with_db("restore-prepare-validation-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    sqlx::query("UPDATE projects SET status = 'stopped' WHERE id = 'app'").execute(&db).await.unwrap();
    server
        .post("/project-backup/projects/app/restore/prepare")
        .json(&json!({ "manifest": direct_import_manifest("app") }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    seed_direct_agent_node(&db).await;
    sqlx::query("UPDATE projects SET node_id = 'rn' WHERE id = 'app'").execute(&db).await.unwrap();
    server
        .post("/project-backup/projects/app/restore/prepare")
        .json(&json!({ "manifest": direct_import_manifest("other") }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    let status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = 'app'").fetch_one(&db).await.unwrap();
    assert_eq!(status, "stopped");
}

#[tokio::test]
async fn restore_existing_agent_token_requires_pending_restore() {
    let (server, db) = logged_in_server_with_db("restore-token-validation-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    seed_direct_agent_node(&db).await;
    sqlx::query("UPDATE projects SET node_id = 'rn', status = 'stopped' WHERE id = 'app'").execute(&db).await.unwrap();
    server
        .post("/project-backup/projects/app/restore/agent-token")
        .json(&json!({ "ttl_seconds": 900 }))
        .await
        .assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn restore_existing_fail_marks_error() {
    let (server, db) = logged_in_server_with_db("restore-fail-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    sqlx::query("UPDATE projects SET status = 'stopped' WHERE id = 'app'").execute(&db).await.unwrap();
    let resp =
        server.post("/project-backup/projects/app/restore/fail").json(&json!({ "error": "replace failed" })).await;
    resp.assert_status(StatusCode::OK);
    let status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = 'app'").fetch_one(&db).await.unwrap();
    assert_eq!(status, "error");
}

#[tokio::test]
async fn restore_status_reports_unknown_without_restore_logs() {
    let (server, _db) = logged_in_server_with_db("restore-status-owner").await;
    server.post("/projects").json(&json!({"id": "app"})).await.assert_status(StatusCode::CREATED);
    let resp = server.get("/project-backup/projects/app/restore/status").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["project_id"], "app");
    assert_eq!(body["state"], "unknown");
}

#[test]
fn apply_monitor_claim_is_exclusive_until_released() {
    assert!(crate::routes::project_backup::claim_apply_monitor("sess-claim"));
    assert!(!crate::routes::project_backup::claim_apply_monitor("sess-claim"));
    crate::routes::project_backup::release_apply_monitor("sess-claim");
    assert!(crate::routes::project_backup::claim_apply_monitor("sess-claim"));
    crate::routes::project_backup::release_apply_monitor("sess-claim");
}
