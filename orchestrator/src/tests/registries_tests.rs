use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::logged_in_server_with;

/// A duplicate registry name stays the documented 400, now with a reason a
/// person can act on; both on create and on rename.
#[tokio::test]
async fn duplicate_registry_name_is_a_400_with_the_reason() {
    let server = logged_in_server_with("testuser").await;

    // The built-in registries are seeded by the migrations.
    let resp =
        server.post("/registries").json(&json!({"name": "Docker Hub", "url": "https://registry.example.com"})).await;
    resp.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(resp.json::<Value>(), json!({"error": "a registry named 'Docker Hub' already exists"}));

    let resp = server.post("/registries").json(&json!({"name": "mine", "url": "https://registry.example.com"})).await;
    resp.assert_status(StatusCode::CREATED);
    let id = resp.json::<Value>()["id"].as_str().unwrap().to_string();

    let resp =
        server.put(format!("/registries/{id}").as_str()).json(&json!({"name": "GitHub Container Registry"})).await;
    resp.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(resp.json::<Value>(), json!({"error": "a registry named 'GitHub Container Registry' already exists"}));
}
