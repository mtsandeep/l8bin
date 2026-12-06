use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::{TEST_SETUP_CODE, test_server};

async fn logged_in_server() -> axum_test::TestServer {
    let server = test_server().await;
    server
        .post("/auth/register")
        .json(&json!({"username": "admin", "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await;
    server.post("/auth/login").json(&json!({"username": "admin", "password": "pass"})).await;
    server
}

#[tokio::test]
async fn list_nodes_returns_local_node() {
    let server = logged_in_server().await;
    let resp = server.get("/nodes").await;
    resp.assert_status(StatusCode::OK);
    let nodes: Value = resp.json();
    let arr = nodes.as_array().unwrap();
    assert!(!arr.is_empty(), "should have at least the local node");
    assert!(arr.iter().any(|n| n["id"] == "local"));
}

#[tokio::test]
async fn list_nodes_requires_auth() {
    let server = test_server().await;
    server.get("/nodes").await.assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn delete_local_node_returns_400() {
    let server = logged_in_server().await;
    server.delete("/nodes/local").await.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn delete_nonexistent_node_returns_204() {
    // Deleting a node that doesn't exist is idempotent — no rows deleted, still 204
    let server = logged_in_server().await;
    server.delete("/nodes/ghost-node").await.assert_status(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn create_node_returns_pending_setup() {
    // create_node no longer does health check — returns pending_setup immediately
    let server = logged_in_server().await;
    let resp = server
        .post("/nodes")
        .json(&json!({
            "name": "test-worker",
            "host": "127.0.0.1",
            "agent_port": 19999
        }))
        .await;
    resp.assert_status(StatusCode::CREATED);
    let body: Value = resp.json();
    assert_eq!(body["status"], "pending_setup");
    assert_eq!(body["name"], "test-worker");
    // agent_secret is shown only at creation
    assert!(!body["agent_secret"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn connect_online_node_returns_ok() {
    let server = logged_in_server().await;
    let resp = server.post("/nodes/local/connect").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["id"], "local");
    assert_eq!(body["status"], "online");
}

#[tokio::test]
async fn update_node_changes_name_and_host_for_agent() {
    let server = logged_in_server().await;
    let created: Value = server
        .post("/nodes")
        .json(&json!({
            "name": "worker-1",
            "host": "10.0.0.10",
            "agent_port": 5083
        }))
        .await
        .json();
    let id = created["id"].as_str().unwrap();

    let updated = server
        .patch(&format!("/nodes/{id}"))
        .json(&json!({
            "name": "worker-renamed",
            "host": "10.0.0.25",
            "agent_port": 5084
        }))
        .await;
    updated.assert_status(StatusCode::OK);
    let body: Value = updated.json();
    assert_eq!(body["name"], "worker-renamed");
    assert_eq!(body["host"], "10.0.0.25");
    assert_eq!(body["agent_port"], 5084);
}

#[tokio::test]
async fn update_local_node_rejects_host_change_but_allows_name() {
    let server = logged_in_server().await;
    server.patch("/nodes/local").json(&json!({ "host": "1.2.3.4" })).await.assert_status(StatusCode::BAD_REQUEST);

    let ok = server.patch("/nodes/local").json(&json!({ "name": "Primary" })).await;
    ok.assert_status(StatusCode::OK);
    let body: Value = ok.json();
    assert_eq!(body["name"], "Primary");
}
