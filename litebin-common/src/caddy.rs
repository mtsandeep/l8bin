use serde_json::{Value, json};

/// Returns a Caddy route that redirects HTTP to HTTPS (308 permanent).
/// Returns `None` for localhost domains where the redirect should be skipped.
pub fn http_to_https_redirect(domain: &str) -> Option<Value> {
    if domain.ends_with("localhost") || domain.ends_with(".sslip.io") || domain.ends_with(".nip.io") {
        return None;
    }
    Some(json!({
        "match": [{ "protocol": "http" }],
        "handle": [{
            "handler": "static_response",
            "status_code": 308,
            "headers": {
                "Location": ["https://{http.request.host}{http.request.uri}"]
            }
        }]
    }))
}

/// Edge compression for proxy routes whose upstreams don't compress:
/// zstd when the client accepts it, gzip otherwise. Already-encoded,
/// partial, tiny, or non-text responses pass through untouched.
pub fn encode_handler() -> Value {
    json!({
        "handler": "encode",
        "encodings": { "gzip": {}, "zstd": {} },
        "prefer": ["zstd", "gzip"]
    })
}

/// Prepend [`encode_handler`] to every route that starts with a
/// `reverse_proxy` (redirects and static responses are left alone).
/// Idempotent.
pub fn add_edge_compression(routes: &mut [Value]) {
    for route in routes.iter_mut() {
        let Some(handles) = route.get_mut("handle").and_then(Value::as_array_mut) else {
            continue;
        };
        if handles.first().is_some_and(|h| h.get("handler").and_then(Value::as_str) == Some("reverse_proxy")) {
            handles.insert(0, encode_handler());
        }
    }
}

/// Scheme of an admin URL that names a Unix socket: `unix:///run/caddy-admin/admin.sock`.
const UNIX_SCHEME: &str = "unix://";
/// Admin address for any `http://` URL. The URL says how we reach Caddy, not
/// where it should bind: `localhost` may be a published container port, which
/// a loopback bind inside the container would break.
const LEGACY_ADMIN_LISTEN: &str = "0.0.0.0:2019";

/// Client for Caddy's admin API. The API has no authentication, so whoever
/// reaches it owns every route. Over a Unix socket only containers that mount
/// the socket's volume can; over TCP every container on a shared network can.
pub struct CaddyClient {
    base_url: String,
    /// `admin.listen` put into every config this client loads.
    admin_listen: String,
    client: reqwest::Client,
}

impl CaddyClient {
    pub fn new(admin_url: &str) -> Self {
        // Local admin API — bounded so a wedged Caddy can't hang callers forever.
        let builder = crate::net::client_builder()
            .connect_timeout(crate::timeouts::CONNECT_LOCAL)
            .timeout(crate::timeouts::CADDY_ADMIN_TOTAL);

        #[cfg(unix)]
        if let Some(path) = admin_url.strip_prefix(UNIX_SCHEME) {
            return Self {
                base_url: "http://localhost".to_string(),
                admin_listen: format!("unix/{path}|0600"),
                client: builder.unix_socket(path).build().unwrap_or_default(),
            };
        }

        Self {
            base_url: admin_url.trim_end_matches('/').to_string(),
            admin_listen: LEGACY_ADMIN_LISTEN.to_string(),
            client: builder.build().unwrap_or_default(),
        }
    }

    /// Replace Caddy's running config. The admin address always comes from this
    /// client: a config that moved it would cut us off from Caddy, or expose
    /// the API again.
    pub async fn load(&self, config: &Value) -> anyhow::Result<reqwest::Response> {
        let config = self.with_admin_listen(config);
        Ok(self.client.post(format!("{}/load", self.base_url)).json(&config).send().await?)
    }

    fn with_admin_listen(&self, config: &Value) -> Value {
        let mut config = config.clone();
        config["admin"]["listen"] = json!(self.admin_listen);
        config
    }

    /// Check if Caddy admin API is reachable
    pub async fn ping(&self) -> anyhow::Result<()> {
        let url = format!("{}/config/", self.base_url);
        self.client.get(&url).send().await?;
        Ok(())
    }
}

/// Log once at startup when the admin API is reachable over the network.
pub fn warn_if_admin_exposed(admin_url: &str) {
    if admin_api_is_exposed(admin_url) {
        tracing::warn!(
            admin_url,
            "Caddy's admin API listens on every network interface, so app containers can reach it — run the installer's update and accept the generated file changes to move it to a private socket, or set the admin URL to unix:///path yourself"
        );
    }
}

/// True for every `http://` URL, loopback included: over TCP the client always
/// binds the API to all interfaces. Empty means no Caddy is configured.
fn admin_api_is_exposed(admin_url: &str) -> bool {
    !admin_url.is_empty() && !admin_url.starts_with(UNIX_SCHEME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_address_follows_the_client_not_the_config() {
        let tcp = CaddyClient::new("http://caddy:2019");
        assert_eq!(tcp.with_admin_listen(&json!({}))["admin"]["listen"], "0.0.0.0:2019");

        #[cfg(unix)]
        {
            let socket = CaddyClient::new("unix:///run/caddy-admin/admin.sock");
            let pushed = json!({ "admin": { "listen": "0.0.0.0:2019" }, "apps": {} });
            let config = socket.with_admin_listen(&pushed);
            assert_eq!(config["admin"]["listen"], "unix//run/caddy-admin/admin.sock|0600");
            assert!(config["apps"].is_object(), "the rest of the config is untouched");
        }
    }

    #[test]
    fn only_a_networked_admin_api_counts_as_exposed() {
        // Loopback too: the config we load still binds Caddy to every interface.
        for exposed in ["http://caddy:2019", "http://localhost:2019", "http://127.0.0.1:2019"] {
            assert!(admin_api_is_exposed(exposed), "{exposed}");
        }
        for private in ["unix:///run/caddy-admin/admin.sock", ""] {
            assert!(!admin_api_is_exposed(private), "{private}");
        }
    }

    /// `load` speaks HTTP over the socket.
    #[cfg(unix)]
    #[tokio::test]
    async fn loads_configs_over_a_unix_socket() {
        use axum::{Json, Router, routing::post};

        let dir = std::env::temp_dir().join(format!("l8b-caddy-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("admin.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let app = Router::new().route("/load", post(|Json(config): Json<Value>| async move { Json(config) }));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = CaddyClient::new(&format!("unix://{}", path.display()));
        let response = client.load(&json!({ "apps": {} })).await.unwrap();

        assert!(response.status().is_success());
        let loaded: Value = response.json().await.unwrap();
        assert_eq!(loaded["admin"]["listen"], format!("unix/{}|0600", path.display()));
        std::fs::remove_dir_all(&dir).ok();
    }
}
