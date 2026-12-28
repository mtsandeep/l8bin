//! Adopted volumes must survive a redeploy submitted without the import-time
//! `x-litebin` block — `l8b ship` and the dashboard paste box never carry it.
//! The stored compose keeps the block and `project_volumes` rows stay verbatim
//! instead of being re-scoped to fresh empty `litebin_{id}_*` volumes.

use axum::http::StatusCode;
use std::path::PathBuf;

use super::helpers::logged_in_server_with_db;

fn cleanup_project_dir(project_id: &str) {
    let _ = std::fs::remove_dir_all(PathBuf::from("projects").join(project_id));
}

async fn insert_imported_project(db: &sqlx::SqlitePool, project_id: &str) {
    let user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE username = ?").bind("adoptuser").fetch_one(db).await.unwrap();
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        r#"INSERT INTO projects
           (id, user_id, image, internal_port, status, node_id, deploy_type, created_at, updated_at)
           VALUES (?, ?, 'postgres:16-alpine', 5432, 'running', 'local', 'compose', ?, ?)"#,
    )
    .bind(project_id)
    .bind(&user_id)
    .bind(now)
    .bind(now)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn redeploy_without_x_litebin_keeps_adopted_volumes_verbatim() {
    let (server, db) = logged_in_server_with_db("adoptuser").await;
    let project_id = "adopt-vol-1";
    cleanup_project_dir(project_id);
    insert_imported_project(&db, project_id).await;

    // What the import stored: the service references the running container's
    // real Docker volume name (compose scoped `pgdata` to `demo-multi_pgdata`
    // at creation), and the adoption metadata records it.
    let stored = r#"
services:
  db:
    image: postgres:16-alpine
    volumes:
      - demo-multi_pgdata:/var/lib/postgresql/data
x-litebin:
  adopted-volumes:
    - demo-multi_pgdata
"#;
    std::fs::create_dir_all(PathBuf::from("projects").join(project_id)).unwrap();
    std::fs::write(PathBuf::from("projects").join(project_id).join("compose.yaml"), stored).unwrap();

    // What a redeploy submits — same services, no `x-litebin` block (a fresh
    // paste in the dashboard deploy form, or `l8b ship` from the repo).
    let submitted = r#"
services:
  db:
    image: postgres:16-alpine
    volumes:
      - demo-multi_pgdata:/var/lib/postgresql/data
"#;
    let resp = server
        .post("/deploy/compose")
        .multipart(axum_test::multipart::MultipartForm::new().add_text("project_id", project_id).add_part(
            "compose",
            axum_test::multipart::Part::text(submitted).file_name("compose.yaml").mime_type("text/yaml"),
        ))
        .await;
    resp.assert_status(StatusCode::OK);

    // The stored compose keeps the block…
    let after = std::fs::read_to_string(PathBuf::from("projects").join(project_id).join("compose.yaml")).unwrap();
    assert!(after.contains("adopted-volumes"), "stored compose lost the block:\n{after}");
    assert!(after.contains("demo-multi_pgdata"), "stored compose lost the adopted name:\n{after}");

    // …and the volume row is verbatim, not litebin-scoped.
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT volume_name FROM project_volumes WHERE project_id = ? AND service_name = 'db'")
            .bind(project_id)
            .fetch_all(&db)
            .await
            .unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert!(names.contains(&"demo-multi_pgdata"), "project_volumes: {names:?}");
    assert!(names.iter().all(|n| !n.starts_with("litebin_")), "project_volumes re-scoped: {names:?}");

    cleanup_project_dir(project_id);
}
