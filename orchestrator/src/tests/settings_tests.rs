use axum::http::StatusCode;
use serde_json::json;

use super::helpers::logged_in_server_with_db;

const OLD_TS: i64 = 1_000;

type ProjectRow = (
    Option<String>, // name
    Option<String>, // description
    Option<String>, // custom_domain
    i64,            // auto_stop_enabled
    i64,            // auto_stop_timeout_mins
    i64,            // auto_start_enabled
    i64,            // allow_raw_ports
    Option<String>, // cmd
    Option<i64>,    // memory_limit_mb
    Option<f64>,    // cpu_limit
    Option<i64>,    // internal_port
    i64,            // updated_at
);

type ServiceLimits = (Option<i64>, Option<f64>, i64);

/// A single-service project at defaults.
async fn insert_project(db: &sqlx::SqlitePool, project_id: &str) {
    let user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE username = ?").bind("settingsuser").fetch_one(db).await.unwrap();
    sqlx::query(
        r#"INSERT INTO projects
           (id, user_id, name, image, internal_port, status, node_id, deploy_type, created_at, updated_at)
           VALUES (?, ?, 'old-name', 'nginx:alpine', 3000, 'stopped', 'local', 'image', ?, ?)"#,
    )
    .bind(project_id)
    .bind(&user_id)
    .bind(OLD_TS)
    .bind(OLD_TS)
    .execute(db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO project_services (project_id, service_name, image, port, is_public, status)
           VALUES (?, 'web', 'nginx:alpine', 3000, 1, 'stopped')"#,
    )
    .bind(project_id)
    .execute(db)
    .await
    .unwrap();
}

/// The row `insert_project` writes.
fn defaults() -> ProjectRow {
    (Some("old-name".into()), None, None, 1, 15, 1, 0, None, None, None, Some(3000), OLD_TS)
}

async fn project_row(db: &sqlx::SqlitePool, project_id: &str) -> ProjectRow {
    sqlx::query_as(
        "SELECT name, description, custom_domain, auto_stop_enabled, auto_stop_timeout_mins, auto_start_enabled,
                allow_raw_ports, cmd, memory_limit_mb, cpu_limit, internal_port, updated_at
         FROM projects WHERE id = ?",
    )
    .bind(project_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn service_limits(db: &sqlx::SqlitePool, project_id: &str) -> ServiceLimits {
    sqlx::query_as(
        "SELECT memory_limit_mb, cpu_limit, limits_overridden FROM project_services
         WHERE project_id = ? AND service_name = 'web'",
    )
    .bind(project_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn project_updated_at(db: &sqlx::SqlitePool, project_id: &str) -> i64 {
    sqlx::query_scalar("SELECT updated_at FROM projects WHERE id = ?").bind(project_id).fetch_one(db).await.unwrap()
}

#[tokio::test]
async fn patch_sets_every_sent_field_and_leaves_the_rest() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "settings-all").await;

    let resp = server
        .patch("/projects/settings-all/settings")
        .json(&json!({
            "name": "renamed",
            "description": "a description",
            "auto_stop_enabled": false,
            "auto_stop_timeout_mins": 45,
            "auto_start_enabled": false,
            "allow_raw_ports": true,
            "cmd": "node server.js",
            "memory_limit_mb": 256,
            "cpu_limit": 1.5,
            "port": 8080,
        }))
        .await;
    resp.assert_status(StatusCode::OK);

    let row = project_row(&db, "settings-all").await;
    assert_eq!(row.0.as_deref(), Some("renamed"));
    assert_eq!(row.1.as_deref(), Some("a description"));
    assert_eq!(row.2, None, "a field left out of the PATCH keeps its value");
    assert_eq!((row.3, row.4, row.5, row.6), (0, 45, 0, 1));
    assert_eq!(row.7.as_deref(), Some("node server.js"));
    assert_eq!((row.8, row.9, row.10), (Some(256), Some(1.5), Some(8080)));
    assert!(row.11 > OLD_TS, "a PATCH must bump updated_at");

    // Resource limits and the app port are mirrored onto the public service row.
    let (memory, cpu, overridden) = service_limits(&db, "settings-all").await;
    let svc_port: i64 =
        sqlx::query_scalar("SELECT port FROM project_services WHERE project_id = ? AND service_name = 'web'")
            .bind("settings-all")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((memory, cpu, overridden, svc_port), (Some(256), Some(1.5), 1, 8080));
}

#[tokio::test]
async fn empty_patch_returns_the_project_without_writing() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "settings-empty").await;

    let resp = server.patch("/projects/settings-empty/settings").json(&json!({})).await;
    resp.assert_status(StatusCode::OK);
    let body: litebin_common::types::Project = resp.json();
    assert_eq!(body.name.as_deref(), Some("old-name"));

    assert_eq!(project_row(&db, "settings-empty").await, defaults());
}

#[tokio::test]
async fn blank_strings_clear_name_description_and_cmd() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "settings-blank").await;

    let resp = server
        .patch("/projects/settings-blank/settings")
        .json(&json!({"description": "to be cleared", "cmd": "to be cleared"}))
        .await;
    resp.assert_status(StatusCode::OK);

    let resp = server
        .patch("/projects/settings-blank/settings")
        .json(&json!({"name": "  ", "description": "", "cmd": ""}))
        .await;
    resp.assert_status(StatusCode::OK);

    // Blank means "clear".
    let row = project_row(&db, "settings-blank").await;
    assert_eq!((row.0, row.1, row.7), (None, None, None));
    let d = defaults();
    assert_eq!((row.2, row.3, row.4, row.5, row.6, row.8, row.9, row.10), (d.2, d.3, d.4, d.5, d.6, d.8, d.9, d.10));
}

#[tokio::test]
async fn custom_domain_is_normalized_then_cleared_by_a_blank_value() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "settings-domain").await;

    let resp =
        server.patch("/projects/settings-domain/settings").json(&json!({"custom_domain": " App.Example.COM "})).await;
    resp.assert_status(StatusCode::OK);
    assert_eq!(project_row(&db, "settings-domain").await.2.as_deref(), Some("app.example.com"));

    let resp = server.patch("/projects/settings-domain/settings").json(&json!({"custom_domain": ""})).await;
    resp.assert_status(StatusCode::OK);
    assert_eq!(project_row(&db, "settings-domain").await.2, None);
}

#[tokio::test]
async fn patch_without_limits_leaves_service_rows_alone() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "settings-nolimits").await;

    let resp = server.patch("/projects/settings-nolimits/settings").json(&json!({"auto_stop_enabled": false})).await;
    resp.assert_status(StatusCode::OK);

    assert_eq!(service_limits(&db, "settings-nolimits").await, (None, None, 0));
}

#[tokio::test]
async fn service_settings_set_limits_and_leave_absent_fields_alone() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "service-limits").await;

    let resp = server
        .patch("/projects/service-limits/services/web/settings")
        .json(&json!({"memory_limit_mb": 512, "cpu_limit": 0.5}))
        .await;
    resp.assert_status(StatusCode::OK);
    assert_eq!(service_limits(&db, "service-limits").await, (Some(512), Some(0.5), 1));
    assert!(project_updated_at(&db, "service-limits").await > OLD_TS);

    // `null` reads as "not sent" in the nested `Option`, so the limit stays.
    let resp =
        server.patch("/projects/service-limits/services/web/settings").json(&json!({"memory_limit_mb": null})).await;
    resp.assert_status(StatusCode::OK);
    assert_eq!(service_limits(&db, "service-limits").await, (Some(512), Some(0.5), 1));
}

#[tokio::test]
async fn empty_service_patch_changes_nothing() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "service-empty").await;

    let resp = server.patch("/projects/service-empty/services/web/settings").json(&json!({})).await;
    resp.assert_status(StatusCode::OK);

    assert_eq!(service_limits(&db, "service-empty").await, (None, None, 0));
    assert_eq!(
        project_updated_at(&db, "service-empty").await,
        OLD_TS,
        "an empty body must not touch the project timestamp"
    );
}

#[tokio::test]
async fn service_settings_reject_an_unknown_service() {
    let (server, db) = logged_in_server_with_db("settingsuser").await;
    insert_project(&db, "service-missing").await;

    let resp = server.patch("/projects/service-missing/services/nope/settings").json(&json!({"cpu_limit": 1.0})).await;
    resp.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(service_limits(&db, "service-missing").await, (None, None, 0));
}
