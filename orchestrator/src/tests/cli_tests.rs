use axum::http::StatusCode;
use serde_json::json;
use sqlx::SqlitePool;

use super::helpers::test_server_with_db;
use crate::cli::{AdminBootstrap, bootstrap_admin};
use crate::routes::device_auth::CODE_ALPHABET;
use crate::setup_code::{issue, startup_notice, verify};

/// Migrated in-memory DB, no router.
async fn migrated_db() -> SqlitePool {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("src/db/migrations").run(&db).await.unwrap();
    db
}

async fn count(db: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"))).fetch_one(db).await.unwrap()
}

async fn stored_code_hash(db: &SqlitePool) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = 'setup_code_hash'").fetch_optional(db).await.unwrap()
}

async fn insert_owner(db: &SqlitePool) {
    sqlx::query("INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at) VALUES ('u1', 'owner', 'x', 0, 0, 0)")
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
async fn bootstrap_admin_creates_admin_with_generated_password() {
    let db = migrated_db().await;

    let AdminBootstrap::Created(created) = bootstrap_admin(&db).await.unwrap() else {
        panic!("a server with no users must get an admin");
    };

    assert_eq!(created.username, "admin");
    assert_eq!(created.password.len(), 24);
    assert!(created.password.bytes().all(|b| b.is_ascii_alphanumeric()), "{}", created.password);

    let (is_admin, password_hash): (bool, String) =
        sqlx::query_as("SELECT is_admin, password_hash FROM users WHERE username = 'admin'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(is_admin);
    assert!(bcrypt::verify(&created.password, &password_hash).unwrap());
    assert_eq!(count(&db, "users").await, 1);
    assert_eq!(count(&db, "deploy_tokens").await, 0);
}

#[tokio::test]
async fn bootstrap_admin_credentials_work_against_the_api() {
    let (server, db) = test_server_with_db().await;

    let AdminBootstrap::Created(created) = bootstrap_admin(&db).await.unwrap() else {
        panic!("a server with no users must get an admin");
    };

    let resp = server
        .post("/auth/login")
        .add_header(litebin_common::routing::PROXY_SECRET_HEADER, crate::rate_limit::proxy_secret())
        .add_header("x-forwarded-for", super::helpers::next_test_ip())
        .json(&json!({"username": "admin", "password": created.password}))
        .await;
    resp.assert_status(StatusCode::OK);
    let body: serde_json::Value = resp.json();
    assert_eq!(body["user"]["is_admin"], true);

    let resp = server.get("/auth/setup").await;
    assert_eq!(resp.json::<serde_json::Value>(), json!({"needs_setup": false}));
    let resp = server
        .post("/auth/register")
        .json(&json!({"username": "mallory", "password": "pass", "setup_code": "any"}))
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
    assert_eq!(resp.json::<serde_json::Value>(), json!({"error": "an admin account already exists"}));
}

#[tokio::test]
async fn bootstrap_admin_skips_server_with_existing_users() {
    let db = migrated_db().await;
    insert_owner(&db).await;

    assert_eq!(bootstrap_admin(&db).await.unwrap(), AdminBootstrap::Exists { user_count: 1 });
    assert_eq!(count(&db, "users").await, 1);
    assert_eq!(count(&db, "deploy_tokens").await, 0);
}

#[tokio::test]
async fn bootstrap_admin_second_run_reports_exists() {
    let db = migrated_db().await;
    assert!(matches!(bootstrap_admin(&db).await.unwrap(), AdminBootstrap::Created(_)));

    assert_eq!(bootstrap_admin(&db).await.unwrap(), AdminBootstrap::Exists { user_count: 1 });
    assert_eq!(count(&db, "users").await, 1);
}

#[tokio::test]
async fn bootstrap_admin_generates_unique_passwords() {
    // Separate pools: each call needs a server with no users.
    let password = |db: SqlitePool| async move {
        match bootstrap_admin(&db).await.unwrap() {
            AdminBootstrap::Created(created) => created.password,
            AdminBootstrap::Exists { .. } => panic!("a server with no users must get an admin"),
        }
    };
    assert_ne!(password(migrated_db().await).await, password(migrated_db().await).await);
}

#[tokio::test]
async fn bootstrap_admin_retires_the_setup_code() {
    let db = migrated_db().await;
    let code = issue(&db).await.unwrap().expect("no users, so a code is issued");
    assert!(verify(&db, &code).await.unwrap());

    bootstrap_admin(&db).await.unwrap();

    assert_eq!(stored_code_hash(&db).await, None);
}

#[tokio::test]
async fn setup_code_is_issued_only_while_no_users() {
    let db = migrated_db().await;

    let code = issue(&db).await.unwrap().expect("no users, so a code is issued");
    assert_eq!(code.len(), 20);
    assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)), "{code}");
    assert_eq!(stored_code_hash(&db).await.as_deref(), Some(crate::setup_code::hash(&code).as_str()));
    assert!(verify(&db, &format!(" {} ", code.to_lowercase())).await.unwrap());
    assert!(!verify(&db, "WRONG").await.unwrap());

    // Re-issuing replaces the code: the earlier one stops working.
    let replacement = issue(&db).await.unwrap().unwrap();
    assert_ne!(replacement, code);
    assert!(!verify(&db, &code).await.unwrap());
    assert!(verify(&db, &replacement).await.unwrap());

    insert_owner(&db).await;
    assert_eq!(issue(&db).await.unwrap(), None);
}

#[tokio::test]
async fn startup_notice_announces_a_new_code_once() {
    let db = migrated_db().await;

    let first = startup_notice(&db).await.unwrap().expect("no users, so a notice");
    assert!(first.contains("no admin account yet"), "{first}");
    let code = first.rsplit(' ').next().unwrap().to_string();
    assert!(verify(&db, &code).await.unwrap(), "the notice must carry the code: {first}");

    // A restart keeps the pending code instead of invalidating the printed one.
    let again = startup_notice(&db).await.unwrap().expect("still no users");
    assert!(again.contains("setup-code"), "{again}");
    assert!(verify(&db, &code).await.unwrap());

    insert_owner(&db).await;
    assert_eq!(startup_notice(&db).await.unwrap(), None);
}
