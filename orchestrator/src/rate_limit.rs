//! Per-IP fixed-window rate limiting for unauthenticated auth endpoints.
//!
//! Trusts the last `X-Forwarded-For` entry only when `X-LiteBin-Proxy` matches
//! the persistent secret Caddy sends; otherwise keys by TCP peer IP.

use std::net::SocketAddr;
use std::sync::OnceLock;

use axum::http::HeaderMap;
use litebin_common::routing::PROXY_SECRET_HEADER;

const WINDOW_SECS: u64 = 60;

static PROXY_SECRET: OnceLock<String> = OnceLock::new();

/// Load or generate the Caddy proxy secret so restarts keep Caddy working.
/// A failed read is an error, not a missing secret: replacing the stored one
/// would lock Caddy out until the next route sync.
pub async fn init_proxy_secret(db: &sqlx::SqlitePool) -> anyhow::Result<()> {
    let existing: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'proxy_secret'")
        .fetch_optional(db)
        .await?
        .filter(|s: &String| !s.is_empty());
    let secret = match existing {
        Some(s) => s,
        None => {
            let s = hex::encode(rand::random::<[u8; 32]>());
            sqlx::query(
                "INSERT INTO settings (key, value) VALUES ('proxy_secret', ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(&s)
            .execute(db)
            .await?;
            s
        }
    };
    let _ = PROXY_SECRET.set(secret);
    Ok(())
}

/// Persistent secret set by Caddy on orchestrator routes.
pub fn proxy_secret() -> &'static str {
    PROXY_SECRET.get_or_init(|| hex::encode(rand::random::<[u8; 32]>()))
}

/// Constant-time check for [`PROXY_SECRET_HEADER`].
pub fn is_trusted_proxy(headers: &HeaderMap) -> bool {
    let Some(got) = headers.get(PROXY_SECRET_HEADER).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    constant_time_eq(got.as_bytes(), proxy_secret().as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Clone, Copy)]
pub enum Policy {
    Login,
    DeviceStart,
    DeviceToken,
}

impl Policy {
    fn limit(self) -> u32 {
        match self {
            Policy::Login => 10,
            Policy::DeviceStart => 5,
            Policy::DeviceToken => 30,
        }
    }
}

fn buckets() -> &'static dashmap::DashMap<String, (u32, std::time::Instant)> {
    static BUCKETS: OnceLock<dashmap::DashMap<String, (u32, std::time::Instant)>> = OnceLock::new();
    BUCKETS.get_or_init(dashmap::DashMap::new)
}

/// Limiting key: last XFF entry for trusted proxy requests, else peer IP.
fn client_key(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if is_trusted_proxy(headers)
        && let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(ip) = xff.split(',').next_back().map(str::trim).filter(|s| !s.is_empty())
    {
        return ip.to_string();
    }
    peer.map(|addr| addr.ip().to_string()).unwrap_or_else(|| "direct".to_string())
}

/// Returns true when the request is allowed. Records the attempt when allowed.
pub fn allow(headers: &HeaderMap, peer: Option<SocketAddr>, policy: Policy) -> bool {
    let key = client_key(headers, peer);
    let now = std::time::Instant::now();

    let mut entry = buckets().entry(format!("{key}:{}", policy.name())).or_insert((0, now));
    let (count, window_start) = entry.value_mut();
    if now.duration_since(*window_start).as_secs() >= WINDOW_SECS {
        *count = 0;
        *window_start = now;
    }
    *count += 1;
    *count <= policy.limit()
}

impl Policy {
    fn name(self) -> &'static str {
        match self {
            Policy::Login => "login",
            Policy::DeviceStart => "device-start",
            Policy::DeviceToken => "device-token",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted_headers_with(ip: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(PROXY_SECRET_HEADER, proxy_secret().parse().unwrap());
        h.insert("x-forwarded-for", ip.parse().unwrap());
        h
    }

    #[test]
    fn allows_up_to_limit_then_blocks() {
        let h = trusted_headers_with("203.0.113.10");
        for _ in 0..Policy::Login.limit() {
            assert!(allow(&h, None, Policy::Login));
        }
        assert!(!allow(&h, None, Policy::Login));
    }

    #[test]
    fn last_xff_entry_is_the_key_spoofing_first_entry_does_not_help() {
        let spoofed = trusted_headers_with("1.2.3.4, 203.0.113.11");
        for _ in 0..Policy::Login.limit() {
            assert!(allow(&spoofed, None, Policy::Login));
        }
        // Same real client IP via a different fake prefix — still blocked.
        let spoofed_again = trusted_headers_with("9.9.9.9, 203.0.113.11");
        assert!(!allow(&spoofed_again, None, Policy::Login));
    }

    #[test]
    fn untrusted_caller_cannot_spoof_xff_or_bypass_limit() {
        let peer: SocketAddr = "172.18.0.9:54321".parse().unwrap();
        for i in 0..Policy::Login.limit() {
            let mut h = HeaderMap::new();
            // Rotate fake XFF without the proxy secret.
            h.insert("x-forwarded-for", format!("198.51.100.{i}").parse().unwrap());
            assert!(allow(&h, Some(peer), Policy::Login));
        }
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "198.51.100.250".parse().unwrap());
        assert!(!allow(&h, Some(peer), Policy::Login), "peer IP must stay rate-limited");
    }

    #[test]
    fn missing_xff_is_rate_limited_by_peer() {
        let peer: SocketAddr = "172.18.0.10:40000".parse().unwrap();
        let h = HeaderMap::new();
        for _ in 0..Policy::Login.limit() {
            assert!(allow(&h, Some(peer), Policy::Login));
        }
        assert!(!allow(&h, Some(peer), Policy::Login));
    }

    #[test]
    fn policies_are_independent() {
        let h = trusted_headers_with("203.0.113.12");
        assert!(allow(&h, None, Policy::Login));
        assert!(allow(&h, None, Policy::DeviceToken));
    }

    #[tokio::test]
    async fn stored_proxy_secret_survives_restarts_and_failed_reads() {
        let (_server, db) = crate::tests::helpers::test_server_with_db().await;
        let stored = || async {
            sqlx::query_scalar::<_, String>("SELECT hex(value) FROM settings WHERE key = 'proxy_secret'")
                .fetch_one(&db)
                .await
                .unwrap()
        };

        init_proxy_secret(&db).await.unwrap();
        let first = stored().await;
        init_proxy_secret(&db).await.unwrap();
        assert_eq!(stored().await, first, "a restart keeps the secret");

        // Not valid text, so reading it fails while writing would still work.
        sqlx::query("UPDATE settings SET value = X'FF' WHERE key = 'proxy_secret'").execute(&db).await.unwrap();
        assert!(init_proxy_secret(&db).await.is_err());
        assert_eq!(stored().await, "FF", "a failed read must not replace the stored secret");
    }

    #[test]
    fn proxy_secret_validation_rejects_missing_and_wrong_values() {
        let empty = HeaderMap::new();
        assert!(!is_trusted_proxy(&empty));

        let mut wrong = HeaderMap::new();
        wrong.insert(PROXY_SECRET_HEADER, "deadbeef".parse().unwrap());
        assert!(!is_trusted_proxy(&wrong));

        let mut ok = HeaderMap::new();
        ok.insert(PROXY_SECRET_HEADER, proxy_secret().parse().unwrap());
        assert!(is_trusted_proxy(&ok));
    }
}
