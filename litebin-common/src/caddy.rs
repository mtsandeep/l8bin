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

pub struct CaddyClient {
    admin_url: String,
    client: reqwest::Client,
}

impl CaddyClient {
    pub fn new(admin_url: &str) -> Self {
        // Local admin API — bounded so a wedged Caddy can't hang callers forever.
        let client = crate::net::client_builder()
            .connect_timeout(crate::timeouts::CONNECT_LOCAL)
            .timeout(crate::timeouts::CADDY_ADMIN_TOTAL)
            .build()
            .unwrap_or_default();
        Self { admin_url: admin_url.trim_end_matches('/').to_string(), client }
    }

    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    pub async fn post_json(&self, url: &str, body: &serde_json::Value) -> anyhow::Result<reqwest::Response> {
        let resp = self.client.post(url).header("Content-Type", "application/json").json(body).send().await?;
        Ok(resp)
    }

    /// Check if Caddy admin API is reachable
    pub async fn ping(&self) -> anyhow::Result<()> {
        let url = format!("{}/config/", self.admin_url);
        self.client.get(&url).send().await?;
        Ok(())
    }
}
