//! Which projects the janitor stops, and that it keeps its hands off busy ones.

use proptest::prelude::*;
use sqlx::SqlitePool;

use super::helpers::{build_test_state, insert_idle_project, test_config};
use crate::sleep::janitor::{claim_idle_project, idle_projects};

const NOW: i64 = 1_800_000_000;

async fn set(db: &SqlitePool, id: &str, column: &str, value: Option<i64>) {
    sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE projects SET {column} = ? WHERE id = ?")))
        .bind(value)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
}

async fn status(db: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM projects WHERE id = ?").bind(id).fetch_one(db).await.unwrap()
}

async fn idle_ids(db: &SqlitePool) -> Vec<String> {
    idle_projects(db, NOW).await.unwrap().into_iter().map(|project| project.id).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(50))]

    /// Idle exactly when the time since the last request reaches the project's own timeout.
    #[test]
    fn a_project_is_idle_once_its_own_timeout_has_passed(
        timeout_mins in 1i64..=10080,
        idle_secs in 0i64..=1_000_000,
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (_, db) = build_test_state(test_config()).await;
            insert_idle_project(&db, "app").await;
            set(&db, "app", "auto_stop_timeout_mins", Some(timeout_mins)).await;
            set(&db, "app", "last_active_at", Some(NOW - idle_secs)).await;

            prop_assert_eq!(!idle_ids(&db).await.is_empty(), idle_secs >= timeout_mins * 60);
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn only_running_web_projects_with_auto_stop_are_swept() {
    let (_, db) = build_test_state(test_config()).await;
    for id in ["idle", "opted-out", "worker", "deploying"] {
        insert_idle_project(&db, id).await;
    }
    set(&db, "opted-out", "auto_stop_enabled", Some(0)).await;
    set(&db, "worker", "is_background", Some(1)).await;
    sqlx::query("UPDATE projects SET status = 'deploying' WHERE id = 'deploying'").execute(&db).await.unwrap();

    assert_eq!(idle_ids(&db).await, ["idle"]);
}

/// Without recorded activity, idleness counts from creation: a project that was just
/// imported is not idle.
#[tokio::test]
async fn a_project_without_activity_is_measured_from_its_creation() {
    let (_, db) = build_test_state(test_config()).await;
    insert_idle_project(&db, "app").await;
    set(&db, "app", "last_active_at", None).await;

    set(&db, "app", "created_at", Some(NOW - 59)).await;
    assert!(idle_ids(&db).await.is_empty());

    set(&db, "app", "created_at", Some(NOW - 60)).await;
    assert_eq!(idle_ids(&db).await, ["app"]);
}

#[tokio::test]
async fn a_project_another_operation_holds_is_left_alone() {
    let (state, db) = build_test_state(test_config()).await;
    insert_idle_project(&db, "app").await;
    let project = idle_projects(&db, NOW).await.unwrap().remove(0);

    let deploy = state.lock_project("app").await.unwrap();
    assert!(claim_idle_project(&state, project.clone()).await.unwrap().is_none());
    assert_eq!(status(&db, "app").await, "running");

    drop(deploy);
    let claimed = claim_idle_project(&state, project).await.unwrap();
    assert!(claimed.is_some());
    assert_eq!(status(&db, "app").await, "stopped");
    assert!(state.try_lock_project("app").is_none(), "held until its containers are down");
}

/// The list is a snapshot; a visitor may arrive before the project's turn comes.
#[tokio::test]
async fn a_project_used_since_it_was_listed_is_left_running() {
    let (state, db) = build_test_state(test_config()).await;
    insert_idle_project(&db, "app").await;
    let project = idle_projects(&db, NOW).await.unwrap().remove(0);

    set(&db, "app", "last_active_at", Some(chrono::Utc::now().timestamp())).await;

    assert!(claim_idle_project(&state, project).await.unwrap().is_none());
    assert_eq!(status(&db, "app").await, "running");
}
