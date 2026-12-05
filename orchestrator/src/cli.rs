//! Out-of-band admin subcommands.
//!
//! These handlers run as their own process invocation (no HTTP server is
//! started, no routes are registered). They are unreachable from the network
//! and only affect local state — useful for recovery scenarios such as a
//! forgotten admin password.

use std::io::{self, Write};

use bcrypt::{DEFAULT_COST, hash};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db;

/// `reset-password` subcommand.
///
/// Prompts interactively for a username and a new password, then writes a
/// fresh bcrypt hash into the `users` table. Intended usage:
///
/// ```text
/// docker exec -it <orchestrator-container> /app/litebin-orchestrator reset-password
/// ```
///
/// Safety notes:
/// - No HTTP route is registered for this — the only way in is process argv.
/// - The DB pool is opened in read-write mode but no migrations are forced;
///   the existing schema is assumed (this matches the running server).
/// - If the server is currently running, SQLite's file locking still keeps
///   the update safe; the affected user's other sessions are not invalidated
///   implicitly — `session_auth_hash` is derived from `password_hash`, so
///   existing cookies become invalid on the next request.
pub async fn reset_password() -> anyhow::Result<()> {
    // We deliberately skip tracing initialization for subcommands so the
    // output stays clean and script-friendly.
    let config = Config::from_env()?;
    let db = db::init_pool(&config.database_url).await?;

    println!("litebin orchestrator — password reset");
    println!();

    let username = prompt("Username: ")?;
    if username.is_empty() {
        anyhow::bail!("username is required");
    }

    // Confirm the user exists before asking for a new password — saves the
    // operator from typing a password only to discover they mistyped the
    // username. We intentionally do NOT reveal whether the user exists to
    // any caller other than the local operator (this is a recovery tool,
    // not an endpoint), so a clear error here is fine.
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = ?)")
        .bind(&username)
        .fetch_one(&db)
        .await?;
    if !exists {
        anyhow::bail!("no user found with username {:?}", username);
    }

    let new_password = rpassword::prompt_password("New password: ")?;
    if new_password.is_empty() {
        anyhow::bail!("password must not be empty");
    }
    let confirm = rpassword::prompt_password("Confirm password: ")?;
    if new_password != confirm {
        anyhow::bail!("passwords did not match");
    }

    let new_hash = hash(new_password.as_bytes(), DEFAULT_COST)?;
    let now = chrono::Utc::now().timestamp();
    let rows = sqlx::query("UPDATE users SET password_hash = ?, updated_at = ? WHERE username = ?")
        .bind(&new_hash)
        .bind(now)
        .bind(&username)
        .execute(&db)
        .await?
        .rows_affected();

    if rows == 0 {
        // Should not happen given the EXISTS check above, but guard anyway.
        anyhow::bail!("no rows updated; user may have been removed mid-flight");
    }

    println!();
    println!("Password for {:?} has been reset.", username);
    println!("Existing sessions for this user are now invalid and must log in again.");
    Ok(())
}

/// `create-admin` subcommand: the initial admin account without the dashboard —
/// username `admin` with a generated password, plus a global admin-scope token with `--token`.
/// Prints `key=value` lines on stdout for the installer to parse. Like `/auth/register`,
/// it only acts while the `users` table is empty; otherwise it reports `status=exists`.
///
/// ```text
/// docker exec litebin-orchestrator /app/litebin-orchestrator create-admin [--token]
/// ```
pub async fn create_admin(with_token: bool) -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let db = db::init_pool(&config.database_url).await?;

    match bootstrap_admin(&db, with_token).await? {
        AdminBootstrap::Created(created) => {
            println!("status=created");
            println!("username={}", created.username);
            println!("password={}", created.password);
            if let Some(token) = &created.token {
                println!("token={token}");
            }
            eprintln!();
            eprintln!("Save these now — only hashes are stored and they cannot be shown again.");
            if created.token.is_some() {
                eprintln!("Use the token from the CLI:  l8b config set --server <url> --token <token>");
            }
        }
        AdminBootstrap::Exists { user_count } => {
            println!("status=exists");
            println!("users={user_count}");
            eprintln!();
            eprintln!("{user_count} user(s) already exist — nothing was created.");
            eprintln!("Manage accounts and access tokens in the dashboard.");
        }
    }
    Ok(())
}

/// Plaintext credentials of a freshly created admin account.
#[derive(Debug, PartialEq, Eq)]
pub struct CreatedAdmin {
    pub username: String,
    pub password: String,
    /// Global admin-scope token, plaintext; `None` unless requested.
    pub token: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AdminBootstrap {
    Created(CreatedAdmin),
    /// Users already exist; nothing was created.
    Exists {
        user_count: i64,
    },
}

pub async fn bootstrap_admin(db: &sqlx::SqlitePool, with_token: bool) -> anyhow::Result<AdminBootstrap> {
    // Alphanumeric only so it pastes unquoted; 24 chars ≈ 143 bits of entropy.
    const PASSWORD_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    const PASSWORD_LEN: usize = 24;
    const ADMIN_USERNAME: &str = "admin";
    const TOKEN_NAME: &str = "installer";

    let password: String =
        (0..PASSWORD_LEN).map(|_| PASSWORD_ALPHABET[rand::random_range(0..PASSWORD_ALPHABET.len())] as char).collect();
    let password_hash = hash(password.as_bytes(), DEFAULT_COST)?;

    // One transaction: a failed token insert must not leave an admin whose password was never printed.
    let mut tx = db.begin().await?;

    // NOT EXISTS keeps the empty-users check atomic with the insert.
    let user_id: Option<String> = sqlx::query_scalar(
        r#"
        INSERT INTO users (id, username, password_hash, email, is_admin, created_at, updated_at)
        SELECT ?, ?, ?, NULL, 1, ?, ?
        WHERE NOT EXISTS (SELECT 1 FROM users)
        RETURNING id
        "#,
    )
    .bind(crate::auth::backend::generate_id())
    .bind(ADMIN_USERNAME)
    .bind(&password_hash)
    .bind(chrono::Utc::now().timestamp())
    .bind(chrono::Utc::now().timestamp())
    .fetch_optional(&mut *tx)
    .await?;

    let Some(user_id) = user_id else {
        tx.rollback().await?;
        let user_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM users").fetch_one(db).await?;
        return Ok(AdminBootstrap::Exists { user_count });
    };

    // Same shape as POST /deploy-tokens: 32 random bytes as hex, stored as a SHA-256 hash.
    let token = if with_token {
        let token_bytes: [u8; 32] = rand::random();
        let token = hex::encode(token_bytes);
        sqlx::query(
            "INSERT INTO deploy_tokens (id, user_id, project_id, token_hash, name, created_at, expires_at, scope) VALUES (?, ?, NULL, ?, ?, ?, NULL, 'admin')",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&user_id)
        .bind(hex::encode(Sha256::digest(token.as_bytes())))
        .bind(TOKEN_NAME)
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *tx)
        .await?;
        Some(token)
    } else {
        None
    };

    tx.commit().await?;

    Ok(AdminBootstrap::Created(CreatedAdmin { username: ADMIN_USERNAME.to_string(), password, token }))
}

/// `set-domain <domain>` subcommand.
///
/// Persists a new platform domain into the settings DB and best-effort
/// re-registers online agents; restart the orchestrator afterwards (boot
/// route sync rebuilds Caddy/DNS/agent configs). Intended usage:
///
/// ```text
/// docker exec -it litebin-orchestrator /app/litebin-orchestrator set-domain <domain>
/// ```
///
/// Safety notes:
/// - No HTTP route is registered for this — the only way in is process argv.
/// - Editing `.env` `DOMAIN` would NOT work: it is an INSERT OR IGNORE seed
///   and the DB row wins once it exists.
pub async fn set_domain(raw: &str) -> anyhow::Result<()> {
    // We deliberately skip tracing initialization for subcommands so the
    // output stays clean and script-friendly.
    let config = Config::from_env()?;
    let db = db::init_pool(&config.database_url).await?;

    let domain = crate::platform::normalize_domain(raw).map_err(|e| anyhow::anyhow!("{e}"))?;

    println!("litebin orchestrator — set platform domain");
    println!();

    let old: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'domain'").fetch_optional(&db).await?;
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('domain', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(&domain)
    .execute(&db)
    .await?;
    println!("domain: {} -> {}", old.as_deref().unwrap_or("(unset)"), domain);

    // Best-effort re-register online agents so their Caddy hosts and wake
    // URLs follow the new domain. Offline agents keep the old registration —
    // re-run node connect (API/dashboard) for them after recovery.
    let poke_subdomain = setting_or(&db, "poke_subdomain", config.poke_subdomain.clone()).await;
    let wake = crate::routes::nodes::wake_report_url_from(&config, &poke_subdomain, &domain);
    let heartbeat = crate::routes::nodes::heartbeat_url_from(&config, &poke_subdomain, &domain);
    let node_clients = std::sync::Arc::new(dashmap::DashMap::new());
    let (ok, errs) =
        crate::routes::nodes::reregister_nodes(&db, &config, &node_clients, &domain, wake, heartbeat).await;
    if ok > 0 {
        println!("re-registered {ok} online agent(s) with the new domain");
    }
    for e in &errs {
        println!("warning: {e}");
    }
    if !errs.is_empty() {
        println!("agents that failed above keep the old domain; re-run node connect for them after restart");
    }
    if ok == 0 && errs.is_empty() {
        println!("no remote agents to re-register");
    }

    let dashboard_subdomain = setting_or(&db, "dashboard_subdomain", config.dashboard_subdomain.clone()).await;
    println!();
    println!("Dashboard will be at https://{dashboard_subdomain}.{domain} after restart.");
    println!("Restart now:  docker compose restart orchestrator");
    Ok(())
}

/// `set-dashboard-subdomain <label>` subcommand.
///
/// Persists the dashboard label into the settings DB; restart the orchestrator
/// afterwards. Intended usage:
///
/// ```text
/// docker exec -it litebin-orchestrator /app/litebin-orchestrator set-dashboard-subdomain <label>
/// ```
pub async fn set_dashboard_subdomain(raw: &str) -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let db = db::init_pool(&config.database_url).await?;

    let label = crate::platform::normalize_subdomain_label(raw).map_err(|e| anyhow::anyhow!("{e}"))?;

    println!("litebin orchestrator — set dashboard subdomain");
    println!();

    let old: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'dashboard_subdomain'").fetch_optional(&db).await?;
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('dashboard_subdomain', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(&label)
    .execute(&db)
    .await?;
    println!("dashboard_subdomain: {} -> {}", old.as_deref().unwrap_or("(unset)"), label);

    let domain = setting_or(&db, "domain", config.domain.clone()).await;
    println!("Dashboard will be at https://{label}.{domain} after restart.");
    println!("Restart now:  docker compose restart orchestrator");
    Ok(())
}

async fn setting_or(db: &sqlx::SqlitePool, key: &str, fallback: String) -> String {
    sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
}

fn prompt(label: &str) -> io::Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf.trim().to_string())
}
