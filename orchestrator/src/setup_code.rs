//! First-run setup code: the one-time secret `/auth/register` requires while
//! no user exists, so the first admin is whoever installed the server rather
//! than the first visitor. Printed by the `setup-code` subcommand.

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::routes::device_auth::CODE_ALPHABET;

/// `settings` key holding the SHA-256 hash of the pending code.
const SETTING_KEY: &str = "setup_code_hash";
/// 31^20 is about 99 bits.
const CODE_LEN: usize = 20;

pub(crate) fn hash(code: &str) -> String {
    hex::encode(Sha256::digest(code.trim().to_uppercase().as_bytes()))
}

fn generate() -> String {
    (0..CODE_LEN).map(|_| CODE_ALPHABET[rand::random_range(0..CODE_ALPHABET.len())] as char).collect()
}

async fn users_exist(db: &SqlitePool) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(db).await?;
    Ok(count > 0)
}

/// A fresh code, replacing any earlier one; `None` once any user exists.
pub async fn issue(db: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    if users_exist(db).await? {
        return Ok(None);
    }
    let code = generate();
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(SETTING_KEY)
    .bind(hash(&code))
    .execute(db)
    .await?;
    Ok(Some(code))
}

/// Like [`issue`], but keeps an already pending code: returns one only when it was created here.
pub async fn ensure(db: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    let pending: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(SETTING_KEY).fetch_optional(db).await?;
    if pending.is_some() {
        return Ok(None);
    }
    issue(db).await
}

/// What to log at startup on a server nobody has claimed yet.
pub async fn startup_notice(db: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    if users_exist(db).await? {
        return Ok(None);
    }
    Ok(Some(match ensure(db).await? {
        Some(code) => {
            format!("first-run setup: no admin account yet. Open the dashboard and enter this setup code to create it: {code}")
        }
        None => "first-run setup: no admin account yet. Print a setup code: docker compose exec orchestrator /app/litebin-orchestrator setup-code".to_string(),
    }))
}

/// Case-insensitive: people may type the code by hand.
pub async fn verify(db: &SqlitePool, code: &str) -> Result<bool, sqlx::Error> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(SETTING_KEY).fetch_optional(db).await?;
    Ok(stored.is_some_and(|stored| stored == hash(code)))
}

pub async fn consume(db: &SqlitePool) {
    let _ = sqlx::query("DELETE FROM settings WHERE key = ?").bind(SETTING_KEY).execute(db).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_ignores_case_and_surrounding_space() {
        assert_eq!(hash(" abcdef "), hash("ABCDEF"));
        assert_ne!(hash("ABCDEF"), hash("ABCDEG"));
    }

    #[test]
    fn generated_codes_are_long_and_unambiguous() {
        for _ in 0..50 {
            let code = generate();
            assert_eq!(code.len(), CODE_LEN);
            assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)), "{code}");
        }
    }
}
