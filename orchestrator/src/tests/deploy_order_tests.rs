//! A deploy keeps its project locked until it is done, and pulls before it removes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum_test::multipart::{MultipartForm, Part};
use axum_test::{TestServer, TestServerConfig};
use serde_json::json;
use tokio::sync::Notify;

use super::helpers::{build_router, build_test_state, insert_idle_project, login, test_config};
use litebin_common::docker::DockerManager;

/// A Docker API with one container of `project`, whose image pulls hang until released and then fail.
struct StubDocker {
    url: String,
    pull_started: Arc<Notify>,
    fail_pull: Arc<Notify>,
    /// `METHOD /path` of every request that changes something.
    writes: Arc<Mutex<Vec<String>>>,
}

async fn stub_docker(project: &str) -> StubDocker {
    let (pull_started, fail_pull) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (started, fail, log) = (pull_started.clone(), fail_pull.clone(), writes.clone());
    let container = json!([{ "Id": "old-container", "Names": [format!("/litebin-{project}")], "State": "running" }]);

    let app = Router::new().fallback(move |request: Request| {
        let (started, fail, log, container) = (started.clone(), fail.clone(), log.clone(), container.clone());
        async move {
            let path = request.uri().path().to_string();
            if request.method() != Method::GET {
                log.lock().unwrap().push(format!("{} {path}", request.method()));
            }
            if path.ends_with("/images/create") {
                started.notify_one();
                fail.notified().await;
                return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "message": "registry is down" })))
                    .into_response();
            }
            if path.ends_with("/containers/json") {
                return axum::Json(container).into_response();
            }
            (StatusCode::NOT_FOUND, axum::Json(json!({ "message": "not found" }))).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    StubDocker { url, pull_started, fail_pull, writes }
}

/// Redeploy `project` through `deploy` with a pull that hangs, then fails.
async fn failed_pull_keeps_the_old_container(project: &str, deploy: impl AsyncFnOnce(&TestServer)) {
    let docker = stub_docker(project).await;
    let (mut state, db) = build_test_state(test_config()).await;
    state.docker = Arc::new(DockerManager::new_for_tests_at(&docker.url));
    let server = TestServer::new_with_config(
        build_router(state.clone()),
        TestServerConfig { save_cookies: true, ..TestServerConfig::new() },
    );
    login(&server, "admin").await;
    insert_idle_project(&db, project).await;

    deploy(&server).await;
    let timeout = Duration::from_secs(20);
    tokio::time::timeout(timeout, docker.pull_started.notified()).await.expect("the deploy pulls the image");

    // The handler has answered; the deploy has not finished.
    assert!(state.try_lock_project(project).is_none(), "the background deploy holds the project");

    docker.fail_pull.notify_one();
    let released = tokio::time::timeout(timeout, state.lock_project(project)).await;
    assert!(released.expect("the deploy ends").is_ok());

    let status: String =
        sqlx::query_scalar("SELECT status FROM projects WHERE id = ?").bind(project).fetch_one(&db).await.unwrap();
    assert_eq!(status, "error");
    let writes = docker.writes.lock().unwrap().clone();
    assert!(!writes.is_empty() && writes.iter().all(|w| w.contains("/images/create")), "only pulled: {writes:?}");
    std::fs::remove_dir_all(litebin_common::types::projects_dir().join(project)).ok();
}

#[tokio::test]
async fn a_failed_image_deploy_leaves_the_old_container_running() {
    failed_pull_keeps_the_old_container("order-single", async |server| {
        let body = json!({ "project_id": "order-single", "image": "example/app:2", "port": 8080 });
        server.put("/deploy").json(&body).await.assert_status_ok();
    })
    .await;
}

#[tokio::test]
async fn a_failed_compose_deploy_leaves_the_old_containers_running() {
    failed_pull_keeps_the_old_container("order-compose", async |server| {
        let compose = "services:\n  web:\n    image: example/app:2\n    ports: [\"8080\"]\n";
        let form = MultipartForm::new()
            .add_text("project_id", "order-compose")
            .add_part("compose", Part::bytes(compose.as_bytes().to_vec()).file_name("compose.yaml"));
        server.post("/deploy/compose").multipart(form).await.assert_status_ok();
    })
    .await;
}
