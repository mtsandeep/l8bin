//! Incremental (layer-mode) image upload: plan fallback and artifact routes.

use axum::http::StatusCode;
use axum_test::{TestServer, TestServerConfig};
use sha2::Digest;

use crate::tests::helpers::{build_router, build_test_state, login, test_config};

async fn server_with_state() -> (crate::AppState, TestServer) {
    let (state, _db) = build_test_state(test_config()).await;
    let server = TestServer::new_with_config(
        build_router(state.clone()),
        TestServerConfig { save_cookies: true, ..TestServerConfig::new() },
    );
    login(&server, "tester").await;
    (state, server)
}

#[tokio::test]
async fn upload_target_falls_back_to_tar_when_layers_unavailable() {
    let (_state, server) = server_with_state().await;

    // No layers in the request → classic response, unchanged (no `layers` field).
    let res = server
        .post("/images/upload-target")
        .json(&serde_json::json!({ "project_id": "p1", "image_id": "sha256:abc" }))
        .await;
    assert_eq!(res.status_code(), StatusCode::OK);
    let body: serde_json::Value = res.json();
    assert!(body["token"].as_str().is_some());
    assert!(body.get("layers").is_none());

    // With layers but Docker dead → inventory unavailable → full-tar fallback (no plan).
    let res = server
        .post("/images/upload-target")
        .json(&serde_json::json!({
            "project_id": "p1",
            "image_id": "sha256:abc",
            "layers": ["sha256:l1"],
            "config_digest": "sha256:abc",
            "manifest_digest": "sha256:m1",
        }))
        .await;
    assert_eq!(res.status_code(), StatusCode::OK);
    let body: serde_json::Value = res.json();
    assert!(body["token"].as_str().is_some());
    assert!(body.get("layers").is_none(), "unavailable inventory falls back to full tar: {body}");
}

#[tokio::test]
async fn layer_blob_routes_verify_and_store_artifacts() {
    let (state, server) = server_with_state().await;

    let config = br#"{"rootfs":{"diff_ids":[]}}"#.to_vec();
    let cfg_hex = hex::encode(sha2::Sha256::digest(&config));
    let cfg_digest = format!("sha256:{cfg_hex}");
    let session = state
        .upload_store
        .mint_layers("p1", "img", "local", 600, vec![cfg_digest.clone()], cfg_digest.clone(), "sha256:man".into())
        .unwrap();

    let chunk_url = format!("/images/upload/{}/blob/{}/chunk/0", session.token, cfg_digest);
    let res = server.post(&chunk_url).add_header("x-total-chunks", "1").bytes(config.clone().into()).await;
    assert_eq!(res.status_code(), StatusCode::OK, "{:?}", res.text());

    let status: serde_json::Value =
        server.get(&format!("/images/upload/{}/blob/{}/status", session.token, cfg_digest)).await.json();
    assert_eq!(status["received"], serde_json::json!([0]));
    assert_eq!(status["total"], 1);

    let res = server.post(&format!("/images/upload/{}/blob/{}/commit", session.token, cfg_digest)).await;
    assert_eq!(res.status_code(), StatusCode::OK, "{:?}", res.text());
    let body: serde_json::Value = res.json();
    assert_eq!(body["digest"], cfg_digest);
    assert!(
        state.upload_store.session_blob_path(&session.token, &cfg_digest).unwrap().exists(),
        "verified blob stored under its digest"
    );

    // Artifacts outside the plan are refused.
    let res = server.get(&format!("/images/upload/{}/blob/sha256:other/status", session.token)).await;
    assert!(!res.status_code().is_success());
}

#[tokio::test]
async fn chunk_routes_resume_only_the_named_payload() {
    let (state, server) = server_with_state().await;
    assert_eq!(state.upload_store.chunk_size(), 16 * 1024 * 1024);
    let mint = || state.upload_store.mint("p1", "img", "local", 600).unwrap().token;
    let received = async |token: &str, hash: &str| -> serde_json::Value {
        server
            .get(&format!("/images/upload/{token}/status"))
            .add_header("x-payload-sha256", hash)
            .add_header("x-total-chunks", "2")
            .await
            .json()
    };
    let (old, new) = ("a".repeat(64), "b".repeat(64));

    let first = mint();
    let res = server
        .post(&format!("/images/upload/{first}/chunk/0"))
        .add_header("x-payload-sha256", old.as_str())
        .add_header("x-total-chunks", "2")
        .bytes("old build".into())
        .await;
    assert_eq!(res.status_code(), StatusCode::OK, "{:?}", res.text());

    // A restarted client resumes, and learns that the server knows the chunk count.
    let body = received(&mint(), &old).await;
    assert_eq!((&body["received"], &body["total"]), (&serde_json::json!([0]), &serde_json::json!(2)));
    // The next build starts clean.
    assert_eq!(received(&mint(), &new).await["received"], serde_json::json!([]));

    // Committing early is refused and keeps the partial upload.
    let res = server.post(&format!("/images/upload/{first}/commit")).await;
    assert_eq!(res.status_code(), StatusCode::CONFLICT);
    assert_eq!(received(&mint(), &old).await["received"], serde_json::json!([0]));

    let res = server
        .post(&format!("/images/upload/{}/chunk/0", mint()))
        .add_header("x-payload-sha256", "../escape")
        .bytes("x".into())
        .await;
    assert_eq!(res.status_code(), StatusCode::BAD_REQUEST);
}
