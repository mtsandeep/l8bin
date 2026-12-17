//! Export directory layout: request validation, `/exports` listings, delete/download rules.

use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::{TestServer, TestServerConfig};
use tokio::sync::Semaphore;

use crate::copy_engine::export_dir;
use crate::tests::helpers::{ExportsDir, build_router, build_test_state, login, test_config, test_server_with_db};

#[tokio::test]
async fn layout_request_accepts_values_and_rejects_bogus() {
    let (server, _db) = test_server_with_db().await;
    login(&server, "tester").await;

    // Deserialization happens first: a bogus layout is rejected before the 404.
    let res = server.post("/projects/nope/export").json(&serde_json::json!({ "layout": "zip" })).await;
    assert!(!res.status_code().is_success());

    // A valid layout reaches the handler (unknown project → 404).
    let res = server.post("/projects/nope/export").json(&serde_json::json!({ "layout": "dir" })).await;
    assert_eq!(res.status_code(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dir_layout_job_reports_directory_field() {
    let _exports = ExportsDir::new("l8b-export-dir-job");
    let (state, db) = build_test_state(test_config()).await;
    let server = TestServer::new_with_config(
        build_router(state.clone()),
        TestServerConfig { save_cookies: true, ..TestServerConfig::new() },
    );
    login(&server, "tester").await;
    let user_id: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1").fetch_one(&db).await.unwrap();
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO projects (id, user_id, name, status, node_id, deploy_type, is_background, \
         auto_stop_enabled, auto_stop_timeout_mins, auto_start_enabled, allow_raw_ports, \
         allow_docker_access, created_at, updated_at) \
         VALUES ('idle', ?, 'Idle', 'stopped', 'local', 'compose', 0, 1, 15, 0, 0, 0, ?, ?)",
    )
    .bind(&user_id)
    .bind(now)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    // Holding the operation lock keeps the job in flight so the running shape is observable.
    let lock = state.project_locks.entry("idle".to_string()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let hold = lock.acquire_owned().await.unwrap();

    let res = server.post("/projects/idle/export").json(&serde_json::json!({ "layout": "dir" })).await;
    assert_eq!(res.status_code(), StatusCode::ACCEPTED);
    let body: serde_json::Value = res.json();
    assert_eq!(body["layout"], "dir");
    let job_id = body["job_id"].as_str().expect("job id").to_string();

    let job: serde_json::Value = server.get(&format!("/exports/jobs/{job_id}")).await.json();
    assert_eq!(job["status"], "running");
    assert!(job["directory"].is_null());
    drop(hold);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let j: serde_json::Value = server.get(&format!("/exports/jobs/{job_id}")).await.json();
        if j["status"] != "running" {
            assert!(j.get("directory").is_some(), "job exposes the directory field: {j}");
            assert!(matches!(j["status"].as_str(), Some("completed") | Some("failed")), "{j}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "export job '{job_id}' did not settle");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The failed job must not leave a staging directory behind.
    let leftovers: Vec<String> = std::fs::read_dir(copy_engine_exports_dir())
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(leftovers.iter().all(|n| !n.contains(".part-")), "staging dir left behind: {leftovers:?}");
}

fn copy_engine_exports_dir() -> std::path::PathBuf {
    crate::copy_engine::exports_dir()
}

#[tokio::test]
async fn exports_listing_shows_complete_dirs_only_and_deletes_them() {
    let exports = ExportsDir::new("l8b-exports-dir-list");
    let (server, _db) = test_server_with_db().await;
    login(&server, "tester").await;

    let dir = exports.dir.join("demo-app");
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::write(dir.join("manifest.json"), b"{}").unwrap();
    std::fs::write(dir.join("project/compose.yaml"), b"services: {}\n").unwrap();
    std::fs::write(dir.join(export_dir::LAST_OK), b"1").unwrap();

    // Hidden staging dir and an incomplete dir are not listed.
    let stage = exports.dir.join(".demo-app.part-abc");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join(export_dir::LAST_OK), b"1").unwrap();
    let incomplete = exports.dir.join("demo-inc");
    std::fs::create_dir_all(&incomplete).unwrap();
    std::fs::write(incomplete.join("manifest.json"), b"{}").unwrap();

    std::fs::write(exports.dir.join("demo-20260101-000000.l8b.tar.gz"), b"fake").unwrap();

    let list: serde_json::Value = server.get("/exports").await.json();
    let entries = list["exports"].as_array().unwrap();
    let by_file = |f: &str| entries.iter().find(|e| e["file"] == f).cloned();
    let dir_entry = by_file("demo-app").expect("dir listed");
    assert_eq!(dir_entry["kind"], "dir");
    assert_eq!(dir_entry["size_bytes"], 2 + 13 + 1);
    let tar_entry = by_file("demo-20260101-000000.l8b.tar.gz").expect("tar listed");
    assert_eq!(tar_entry["kind"], "tar");
    assert!(by_file(".demo-app.part-abc").is_none(), "staging dir must stay hidden");
    assert!(by_file("demo-inc").is_none(), "incomplete dir is not listed");

    // Directories are read on disk — no HTTP download.
    let res = server.get("/exports/demo-app").await;
    assert_eq!(res.status_code(), StatusCode::BAD_REQUEST);

    let res = server.delete("/exports/demo-app").await;
    assert_eq!(res.status_code(), StatusCode::NO_CONTENT);
    assert!(!dir.exists(), "directory removed");
    let res = server.delete("/exports/demo-app").await;
    assert_eq!(res.status_code(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn export_dir_sync_lists_hashes_and_streams_regular_files() {
    let exports = ExportsDir::new("l8b-export-dir-sync");
    let (server, _db) = test_server_with_db().await;
    login(&server, "tester").await;

    let dir = exports.dir.join("demo-app");
    std::fs::create_dir_all(dir.join("project/empty")).unwrap();
    std::fs::write(dir.join("manifest.json"), b"{}").unwrap();
    std::fs::write(dir.join("project/compose.yaml"), b"services: {}\n").unwrap();
    std::fs::write(dir.join("project/data.bin"), b"abc").unwrap();
    let blob_hex = "a".repeat(64);
    std::fs::create_dir_all(dir.join("images/blobs/sha256")).unwrap();
    std::fs::write(dir.join(format!("images/blobs/sha256/{blob_hex}")), b"opaque").unwrap();
    std::fs::write(dir.join(export_dir::LAST_OK), b"1").unwrap();

    let stage = exports.dir.join(".demo-app.part-abc");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join(export_dir::LAST_OK), b"1").unwrap();
    let incomplete = exports.dir.join("demo-inc");
    std::fs::create_dir_all(&incomplete).unwrap();

    for name in [".demo-app.part-abc", "demo-inc", "missing"] {
        let res = server.get(&format!("/exports/dirs/{name}")).await;
        assert_eq!(res.status_code(), StatusCode::NOT_FOUND, "{name}");
    }

    let res = server.get("/exports/dirs/demo-app").await;
    assert_eq!(res.status_code(), StatusCode::OK);
    let listing: serde_json::Value = res.json();
    assert_eq!(listing["directory"], "demo-app");
    let entries = listing["entries"].as_array().expect("entries");
    let paths: Vec<&str> = entries.iter().map(|entry| entry["path"].as_str().unwrap()).collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted, "entries are sorted by path");
    let entry = |path: &str| entries.iter().find(|e| e["path"] == path).expect(path);

    let compose = entry("project/compose.yaml");
    assert_eq!(compose["kind"], "file");
    assert_eq!(compose["size"], 13);
    assert_eq!(compose["sha256"], hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"services: {}\n")));
    assert!(compose["target"].is_null());
    assert!(compose["mode"].as_u64().unwrap() > 0);

    let blob = entry(&format!("images/blobs/sha256/{blob_hex}"));
    assert_eq!(blob["kind"], "file");
    assert_eq!(blob["sha256"], blob_hex, "image blob digest comes from its path");
    let empty = entry("project/empty");
    assert_eq!(empty["kind"], "dir");
    assert!(empty["sha256"].is_null());

    let res = server.get("/exports/dirs/demo-app/file?path=project/compose.yaml").await;
    assert_eq!(res.status_code(), StatusCode::OK);
    assert_eq!(res.text(), "services: {}\n");

    for path in ["project", "missing.txt", "../escape", "/etc/passwd"] {
        let encoded = path.replace('/', "%2F");
        let res = server.get(&format!("/exports/dirs/demo-app/file?path={encoded}")).await;
        assert!(
            matches!(res.status_code(), StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND),
            "{path}: {}",
            res.status_code()
        );
    }
    let res = server.get("/exports/dirs/demo-app/file?path=project").await;
    assert_eq!(res.status_code(), StatusCode::BAD_REQUEST, "directories are not streamed");
    let res = server.get("/exports/dirs/demo-inc/file?path=manifest.json").await;
    assert_eq!(res.status_code(), StatusCode::NOT_FOUND, "incomplete dirs are refused");
}

#[cfg(unix)]
#[tokio::test]
async fn export_dir_sync_reports_symlinks_without_streaming_them() {
    let exports = ExportsDir::new("l8b-export-dir-symlink");
    let (server, _db) = test_server_with_db().await;
    login(&server, "tester").await;

    let dir = exports.dir.join("demo-link");
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::write(dir.join("project/real.txt"), b"real").unwrap();
    std::os::unix::fs::symlink("real.txt", dir.join("project/link.txt")).unwrap();
    std::fs::write(dir.join(export_dir::LAST_OK), b"1").unwrap();

    let listing: serde_json::Value = server.get("/exports/dirs/demo-link").await.json();
    let entries = listing["entries"].as_array().expect("entries");
    let link = entries.iter().find(|e| e["path"] == "project/link.txt").expect("symlink entry");
    assert_eq!(link["kind"], "symlink");
    assert_eq!(link["target"], "real.txt");
    assert!(link["sha256"].is_null());

    let res = server.get("/exports/dirs/demo-link/file?path=project/link.txt").await;
    assert_eq!(res.status_code(), StatusCode::BAD_REQUEST);
    let res = server.get("/exports/dirs/demo-link/file?path=project/real.txt").await;
    assert_eq!(res.status_code(), StatusCode::OK);
    assert_eq!(res.text(), "real");
}
