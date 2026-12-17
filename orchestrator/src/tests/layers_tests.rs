//! Layer-endpoint tests. Docker is the dead test endpoint, so these cover the
//! cache paths and fallbacks.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::logged_in_server_with_db;

const LAYER_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const LAYER_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LAYER_C: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

async fn insert_node_layers(db: &sqlx::SqlitePool, node_id: &str, layers: &[&str], age_secs: i64) {
    let refreshed_at = chrono::Utc::now().timestamp() - age_secs;
    let layers_json = serde_json::to_string(&layers).expect("encode layers");
    sqlx::query(
        "INSERT INTO node_layers (node_id, layers, refreshed_at) VALUES (?, ?, ?) \
         ON CONFLICT(node_id) DO UPDATE SET layers = excluded.layers, refreshed_at = excluded.refreshed_at",
    )
    .bind(node_id)
    .bind(layers_json)
    .bind(refreshed_at)
    .execute(db)
    .await
    .expect("insert node_layers row");
}

#[tokio::test]
async fn fresh_inventory_is_served_and_check_splits_layers() {
    let (server, db) = logged_in_server_with_db("layers-a").await;
    insert_node_layers(&db, "local", &[LAYER_A, LAYER_B], 0).await;

    let res = server.get("/nodes/local/layers").await;
    res.assert_status(StatusCode::OK);
    let body: Value = res.json();
    assert_eq!(body["node_id"], "local");
    assert_eq!(body["layers"], json!([LAYER_A, LAYER_B]));
    assert!(body["refreshed_at"].as_str().is_some_and(|s| s.ends_with('Z')), "refreshed_at is RFC 3339 UTC");

    let res = server.post("/nodes/local/layers/check").json(&json!({ "layers": [LAYER_A, LAYER_C] })).await;
    res.assert_status(StatusCode::OK);
    let body: Value = res.json();
    assert_eq!(body["present"], json!([LAYER_A]));
    assert_eq!(body["missing"], json!([LAYER_C]));
}

#[tokio::test]
async fn unknown_node_is_404() {
    let (server, _db) = logged_in_server_with_db("layers-b").await;
    let res = server.get("/nodes/no-such-node/layers").await;
    res.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn check_rejects_non_diffid_layers() {
    let (server, db) = logged_in_server_with_db("layers-c").await;
    insert_node_layers(&db, "local", &[LAYER_A], 0).await;

    let res = server.post("/nodes/local/layers/check").json(&json!({ "layers": ["latest"] })).await;
    res.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn stale_inventory_refreshes_and_surfaces_docker_failure() {
    let (server, db) = logged_in_server_with_db("layers-d").await;
    insert_node_layers(&db, "local", &[LAYER_A], 3600).await;

    let res = server.get("/nodes/local/layers").await;
    assert!(res.status_code().is_server_error(), "stale cache must attempt a Docker read, got {}", res.status_code());
}

#[tokio::test]
async fn refresh_param_bypasses_fresh_cache() {
    let (server, db) = logged_in_server_with_db("layers-e").await;
    insert_node_layers(&db, "local", &[LAYER_A], 0).await;

    let res = server.get("/nodes/local/layers?refresh=true").await;
    assert!(res.status_code().is_server_error(), "refresh=true must bypass the cache, got {}", res.status_code());
}

#[tokio::test]
async fn image_layers_falls_back_to_recorded_manifest_for_image_ids() {
    let (server, db) = logged_in_server_with_db("layers-f").await;
    let layers_json = serde_json::to_string(&vec![LAYER_A, LAYER_B]).expect("encode layers");
    sqlx::query("INSERT INTO image_layers (image_id, layers) VALUES (?, ?)")
        .bind("sha256:feedface")
        .bind(layers_json)
        .execute(&db)
        .await
        .expect("insert image_layers row");

    // Node path fails (dead Docker) → the recorded manifest answers.
    let res = server.get("/images/layers?image=sha256:feedface").await;
    res.assert_status(StatusCode::OK);
    let body: Value = res.json();
    assert_eq!(body["image_id"], "sha256:feedface");
    assert_eq!(body["layers"], json!([LAYER_A, LAYER_B]));
}

#[tokio::test]
async fn image_layers_without_cache_errors() {
    let (server, _db) = logged_in_server_with_db("layers-g").await;
    let res = server.get("/images/layers?image=sha256:not-a-known-image").await;
    assert!(!res.status_code().is_success());
}
