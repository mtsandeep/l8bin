pub mod models;
pub mod service_rows;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::str::FromStr;
use std::time::Duration;

pub async fn init_pool(database_url: &str) -> anyhow::Result<SqlitePool> {
    // Ensure the data directory exists
    if let Some(path) = database_url.strip_prefix("sqlite:")
        && let Some(parent) = std::path::Path::new(path).parent()
    {
        std::fs::create_dir_all(parent)?;
    }

    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new().max_connections(10).connect_with(options).await?;

    // Enable WAL mode for better concurrent read performance
    sqlx::query("PRAGMA journal_mode=WAL").execute(&pool).await?;

    sqlx::migrate!("src/db/migrations").run(&pool).await?;

    tracing::info!("database migrations complete");
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::init_pool;

    #[tokio::test]
    async fn init_pool_opens_a_file_database_in_wal_mode() {
        let dir = std::env::temp_dir().join(format!("l8b-pool-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("sqlite:{}/data/litebin.db", dir.to_string_lossy().replace('\\', "/"));

        let pool = init_pool(&url).await.expect("pool");

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&pool).await.unwrap();
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&pool).await.unwrap();
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout").fetch_one(&pool).await.unwrap();
        assert_eq!((journal_mode.as_str(), foreign_keys, busy_timeout), ("wal", 1, 5000));

        let version: String = sqlx::query_scalar("SELECT sqlite_version()").fetch_one(&pool).await.unwrap();
        let mut release = version.split('.').map(|part| part.parse::<u32>().expect("sqlite_version()"));
        assert!(
            (release.next(), release.next()) >= (Some(3), Some(54)),
            "bundled SQLite {version} predates the CVE-2026-119375 fix"
        );

        // A write on one connection is visible on another.
        {
            let mut writer = pool.acquire().await.unwrap();
            let mut reader = pool.acquire().await.unwrap();
            sqlx::query("INSERT INTO settings (key, value) VALUES ('pool-test', 'written')")
                .execute(&mut *writer)
                .await
                .unwrap();
            let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'pool-test'")
                .fetch_one(&mut *reader)
                .await
                .unwrap();
            assert_eq!(value, "written");
        }

        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
