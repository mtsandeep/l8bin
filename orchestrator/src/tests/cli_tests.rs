use axum::http::StatusCode;
use bcrypt::verify;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::helpers::test_server_with_db;
use crate::cli::{AdminBootstrap, bootstrap_admin};

/// Migrated in-memory DB, no router.
async fn migrated_db() -> SqlitePool {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("src/db/migrations").run(&db).await.unwrap();
    db
}

async fn count(db: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}")).fetch_one(db).await.unwrap()
}

#[tokio::test]
async fn bootstrap_admin_creates_admin_with_generated_password() {
    let db = migrated_db().await;

    let AdminBootstrap::Created(created) = bootstrap_admin(&db, false).await.unwrap() else {
        panic!("a server with no users must get an admin");
    };

    assert_eq!(created.username, "admin");
    assert_eq!(created.password.len(), 24);
    assert!(created.password.bytes().all(|b| b.is_ascii_alphanumeric()), "{}", created.password);
    assert!(created.token.is_none());

    let (is_admin, password_hash): (bool, String) =
        sqlx::query_as("SELECT is_admin, password_hash FROM users WHERE username = 'admin'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(is_admin);
    assert!(verify(&created.password, &password_hash).unwrap());
    assert_eq!(count(&db, "users").await, 1);
    assert_eq!(count(&db, "deploy_tokens").await, 0);
}

#[tokio::test]
async fn bootstrap_admin_token_is_global_admin_scope() {
    let db = migrated_db().await;

    let AdminBootstrap::Created(created) = bootstrap_admin(&db, true).await.unwrap() else {
        panic!("a server with no users must get an admin");
    };
    let token = created.token.expect("token was requested");
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    let (owner, scope, project_id, expires_at, stored_hash): (String, String, Option<String>, Option<i64>, String) =
        sqlx::query_as("SELECT user_id, scope, project_id, expires_at, token_hash FROM deploy_tokens")
            .fetch_one(&db)
            .await
            .unwrap();
    let admin_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'").fetch_one(&db).await.unwrap();
    assert_eq!(owner, admin_id);
    assert_eq!(scope, "admin");
    assert_eq!(project_id, None);
    assert_eq!(expires_at, None);
    assert_eq!(stored_hash, hex::encode(Sha256::digest(token.as_bytes())));
}

#[tokio::test]
async fn bootstrap_admin_credentials_work_against_the_api() {
    let (server, db) = test_server_with_db().await;

    let AdminBootstrap::Created(created) = bootstrap_admin(&db, true).await.unwrap() else {
        panic!("a server with no users must get an admin");
    };
    let auth = format!("Bearer {}", created.token.unwrap());

    // Bearer-only checks first: the test server keeps the login cookie afterwards.
    server.get("/settings").await.assert_status(StatusCode::UNAUTHORIZED);
    server.get("/settings").add_header("authorization", auth).await.assert_status(StatusCode::OK);

    let resp = server.post("/auth/login").json(&json!({"username": "admin", "password": created.password})).await;
    resp.assert_status(StatusCode::OK);
    let body: serde_json::Value = resp.json();
    assert_eq!(body["user"]["is_admin"], true);
}

/// Same rule as /auth/register: any existing user means nothing is created.
#[tokio::test]
async fn bootstrap_admin_skips_server_with_existing_users() {
    let db = migrated_db().await;
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) VALUES ('u1', 'owner', 'x', 0, 0, 0)",
    )
    .execute(&db)
    .await
    .unwrap();

    assert_eq!(bootstrap_admin(&db, true).await.unwrap(), AdminBootstrap::Exists { user_count: 1 });
    assert_eq!(count(&db, "users").await, 1);
    assert_eq!(count(&db, "deploy_tokens").await, 0);
}

#[tokio::test]
async fn bootstrap_admin_second_run_reports_exists() {
    let db = migrated_db().await;
    assert!(matches!(bootstrap_admin(&db, true).await.unwrap(), AdminBootstrap::Created(_)));

    assert_eq!(bootstrap_admin(&db, true).await.unwrap(), AdminBootstrap::Exists { user_count: 1 });
    assert_eq!(count(&db, "users").await, 1);
    assert_eq!(count(&db, "deploy_tokens").await, 1);
}

#[tokio::test]
async fn bootstrap_admin_generates_unique_secrets() {
    // Separate pools: each call needs a server with no users.
    let run = |db: SqlitePool| async move {
        match bootstrap_admin(&db, true).await.unwrap() {
            AdminBootstrap::Created(created) => (created.password, created.token.unwrap()),
            AdminBootstrap::Exists { .. } => panic!("a server with no users must get an admin"),
        }
    };
    let (password_a, token_a) = run(migrated_db().await).await;
    let (password_b, token_b) = run(migrated_db().await).await;
    assert_ne!(password_a, password_b);
    assert_ne!(token_a, token_b);
}
