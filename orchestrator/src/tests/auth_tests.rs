use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::{TEST_SETUP_CODE, test_server, test_server_with_db};

#[tokio::test]
async fn register_creates_user() {
    let server = test_server().await;

    let resp = server
        .post("/auth/register")
        .json(&json!({"username": "alice", "password": "secret123", "setup_code": TEST_SETUP_CODE}))
        .await;

    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["user"]["username"], "alice");
    assert_eq!(body["user"]["is_admin"], true);
}

/// Register is initial-setup-only; after the first user is created,
/// further registrations are forbidden (403).
#[tokio::test]
async fn register_duplicate_username_returns_forbidden() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "bob", "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await
        .assert_status(StatusCode::OK);

    server
        .post("/auth/register")
        .json(&json!({"username": "bob", "password": "other", "setup_code": TEST_SETUP_CODE}))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn register_without_setup_code_is_rejected() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "mallory", "password": "secret123"}))
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    let resp = server
        .post("/auth/register")
        .json(&json!({"username": "mallory", "password": "secret123", "setup_code": "WRONG"}))
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
    assert_eq!(resp.json::<Value>(), json!({"error": "invalid setup code"}));

    let resp = server.get("/auth/setup").await;
    assert_eq!(resp.json::<Value>(), json!({"needs_setup": true}));
}

#[tokio::test]
async fn setup_code_is_typed_case_insensitively_and_retired_with_the_first_admin() {
    let (server, db) = test_server_with_db().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "heidi", "password": "pass", "setup_code": TEST_SETUP_CODE.to_lowercase()}))
        .await
        .assert_status(StatusCode::OK);

    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM settings WHERE key = 'setup_code_hash'").fetch_one(&db).await.unwrap();
    assert_eq!(pending, 0);

    let resp = server
        .post("/auth/register")
        .json(&json!({"username": "mallory", "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
    assert_eq!(resp.json::<Value>(), json!({"error": "an admin account already exists"}));
}

#[tokio::test]
async fn login_with_valid_credentials_returns_user() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "carol", "password": "mypass", "setup_code": TEST_SETUP_CODE}))
        .await;

    let resp = server.post("/auth/login").json(&json!({"username": "carol", "password": "mypass"})).await;

    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["user"]["username"], "carol");
}

#[tokio::test]
async fn login_with_wrong_password_returns_401() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "dave", "password": "correct", "setup_code": TEST_SETUP_CODE}))
        .await;

    server
        .post("/auth/login")
        .json(&json!({"username": "dave", "password": "wrong"}))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_without_session_returns_401() {
    let server = test_server().await;
    server.get("/auth/me").await.assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_after_login_returns_user() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "eve", "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await;

    server.post("/auth/login").json(&json!({"username": "eve", "password": "pass"})).await;

    let resp = server.get("/auth/me").await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["username"], "eve");
}

#[tokio::test]
async fn logout_clears_session() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "frank", "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await;
    server.post("/auth/login").json(&json!({"username": "frank", "password": "pass"})).await;

    server.post("/auth/logout").await.assert_status(StatusCode::OK);
    server.get("/auth/me").await.assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn change_password_works() {
    let server = test_server().await;

    server
        .post("/auth/register")
        .json(&json!({"username": "grace", "password": "oldpass", "setup_code": TEST_SETUP_CODE}))
        .await;
    let ip = super::helpers::next_test_ip();
    let secret = crate::rate_limit::proxy_secret();
    server
        .post("/auth/login")
        .add_header(litebin_common::routing::PROXY_SECRET_HEADER, secret)
        .add_header("x-forwarded-for", ip.clone())
        .json(&json!({"username": "grace", "password": "oldpass"}))
        .await;

    server
        .post("/auth/change-password")
        .json(&json!({"current_password": "oldpass", "new_password": "newpass"}))
        .await
        .assert_status(StatusCode::OK);

    // Old password no longer works
    server
        .post("/auth/login")
        .add_header(litebin_common::routing::PROXY_SECRET_HEADER, secret)
        .add_header("x-forwarded-for", ip.clone())
        .json(&json!({"username": "grace", "password": "oldpass"}))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // New password works
    server
        .post("/auth/login")
        .add_header(litebin_common::routing::PROXY_SECRET_HEADER, secret)
        .add_header("x-forwarded-for", ip)
        .json(&json!({"username": "grace", "password": "newpass"}))
        .await
        .assert_status(StatusCode::OK);
}
