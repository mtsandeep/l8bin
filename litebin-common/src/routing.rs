use async_trait::async_trait;
use serde_json::{Value, json};

use crate::caddy::{CaddyClient, http_to_https_redirect};
use crate::types::RoutingMode;

/// Longest-match path-route resolver: route paths may be exact ("/api") or
/// glob ("/api/*"); both match the path itself and everything under it.
pub fn match_path_route(routes: &[(String, String)], path: &str) -> Option<String> {
    let base = |rp: &str| -> String {
        let trimmed = rp.trim_matches('/');
        let no_glob = trimmed.strip_suffix('*').unwrap_or(trimmed).trim_matches('/');
        format!("/{}", no_glob)
    };
    let req = format!("/{}", path.trim_matches('/'));
    routes
        .iter()
        .filter(|(rp, _)| {
            let b = base(rp);
            req == b || req.starts_with(&format!("{b}/"))
        })
        .max_by_key(|(rp, _)| base(rp).len())
        .map(|(_, up)| up.clone())
}

/// Global route answering the waiting page's poll path on ANY host — kept
/// ahead of host routes so the app never sees this traffic and manual visits
/// get the waker's JSON instead of the app's 404.
pub fn wake_wait_route(upstream: &str) -> Value {
    json!({
        "match": [{ "path": [crate::wake_wait::WAKE_WAIT_PATH] }],
        "handle": [{
            "handler": "reverse_proxy",
            "upstreams": [{ "dial": upstream }]
        }]
    })
}

/// Build the `handle_response` block that catches 502/503/504 from upstream
/// and proxies the request to the orchestrator for auto-wake.
pub fn wake_fallback_handle(upstream: &str) -> Value {
    json!([{
        "match": { "status_code": [502, 503, 504] },
        "routes": [{
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": upstream }]
            }]
        }]
    }])
}

/// Pre-resolved routing info for a single project.
/// The orchestrator builds these by joining project data with node data.
#[derive(Debug, Clone)]
pub struct ProjectRoute {
    pub project_id: String,
    /// Resolved upstream: "litebin-{id}:{port}" (local) or "10.0.1.5:443" (remote via TLS)
    pub upstream: String,
    /// The subdomain host: "{project_id}.{domain}"
    pub subdomain_host: String,
    /// Optional custom domain, e.g. "app.example.com"
    pub custom_domain: Option<String>,
    /// Which node this project runs on (None or "local" = master)
    pub node_id: Option<String>,
    /// Public-facing IP of the node (for DNS A records in cloudflare_dns mode)
    pub node_public_ip: Option<String>,
    /// If set, Caddy rewrites the Host header to this value before proxying.
    /// Used for sleeping custom domain routes so the waker receives the subdomain form.
    pub host_rewrite: Option<String>,
    /// Whether the upstream connection requires TLS (true for remote agent Caddy).
    pub upstream_tls: bool,
    /// Docker-network upstream for direct container access: "litebin-{id}:{port}".
    /// Used by agent Caddy in cloudflare_dns mode to proxy to local containers.
    pub container_upstream: Option<String>,
    /// Demo hosts enter through the orchestrator's gatekeeper: the master's Caddy
    /// dials `upstream` (the orchestrator) and never the container. The node's own
    /// Caddy still dials `container_upstream` — that is the orchestrator's way in.
    pub gatekeeper: bool,
    /// Custom routing rules (path-based and subdomain-based) for this project.
    pub custom_routes: Vec<ProjectCustomRoute>,
}

/// A custom routing rule for a project (path-based or subdomain-based).
#[derive(Debug, Clone)]
pub struct ProjectCustomRoute {
    pub id: String,
    pub project_id: String,
    pub route_type: String, // "path" or "alias"
    pub path: Option<String>,
    pub subdomain: Option<String>,
    pub upstream: String,
    pub priority: i64,
}

#[derive(Debug, Default)]
pub struct DnsSyncResult {
    pub created: usize,
    pub deleted: usize,
    pub repointed: usize,
    pub unchanged: usize,
    pub errors: usize,
    /// Skipped conflicts — re-pointed only by a forced sync.
    pub skipped: usize,
    pub conflicts: Vec<DnsConflict>,
}

/// An existing record whose IP is neither the master's nor any node's.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct DnsConflict {
    pub name: String,
    pub current_ip: String,
    pub desired_ip: String,
}

#[async_trait]
pub trait RoutingProvider: Send + Sync {
    /// Which routing mode this provider implements (e.g. zone building).
    fn routing_mode(&self) -> RoutingMode;

    #[allow(clippy::too_many_arguments)] // route-push shape; a struct would obscure it
    async fn sync_routes(
        &self,
        projects: &[ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_upstream: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
        sync_dns: bool,
    ) -> anyhow::Result<()>;

    /// Sync only DNS records (no Caddy config changes). Returns counts.
    /// Default implementation is a no-op for routers that don't manage DNS.
    async fn sync_dns_only(
        &self,
        _projects: &[ProjectRoute],
        _domain: &str,
        _dashboard_subdomain: &str,
        _poke_subdomain: &str,
        _force: bool,
    ) -> anyhow::Result<DnsSyncResult> {
        Ok(DnsSyncResult::default())
    }
}

// ── Master Proxy Router (Mode A) ──────────────────────────────────────────────

/// Header set by Caddy on routes targeting the orchestrator.
pub const PROXY_SECRET_HEADER: &str = "X-LiteBin-Proxy";

/// Overwrite [`PROXY_SECRET_HEADER`] on every `reverse_proxy` handler dialing `orchestrator_upstream`.
pub fn inject_proxy_secret_header(config: &mut Value, orchestrator_upstream: &str, secret: &str) {
    match config {
        Value::Object(map) => {
            let is_orch_proxy = map.get("handler").and_then(Value::as_str) == Some("reverse_proxy")
                && map.get("upstreams").and_then(Value::as_array).is_some_and(|upstreams| {
                    upstreams.iter().any(|u| u.get("dial").and_then(Value::as_str) == Some(orchestrator_upstream))
                });
            if is_orch_proxy {
                let headers = map.entry("headers").or_insert_with(|| json!({}));
                let req = headers.as_object_mut().map(|h| h.entry("request").or_insert_with(|| json!({})));
                if let Some(set) =
                    req.and_then(Value::as_object_mut).map(|r| r.entry("set").or_insert_with(|| json!({})))
                    && let Some(set_obj) = set.as_object_mut()
                {
                    set_obj.insert(PROXY_SECRET_HEADER.to_string(), json!([secret]));
                }
            }
            for value in map.values_mut() {
                inject_proxy_secret_header(value, orchestrator_upstream, secret);
            }
        }
        Value::Array(items) => {
            for item in items {
                inject_proxy_secret_header(item, orchestrator_upstream, secret);
            }
        }
        _ => {}
    }
}

/// Routes all traffic through the master node's Caddy.
/// Handles TLS termination, On-Demand TLS, custom domains, and www redirects.
pub struct MasterProxyRouter {
    caddy: CaddyClient,
    /// Path to CA cert inside the Caddy container (e.g. "/certs/ca.pem").
    /// Used to verify TLS connections to remote agent Caddys.
    ca_cert_path: String,
    proxy_secret: Option<String>,
}

impl MasterProxyRouter {
    pub fn new(caddy: CaddyClient, ca_cert_path: String) -> Self {
        Self { caddy, ca_cert_path, proxy_secret: None }
    }

    pub fn with_proxy_secret(mut self, secret: impl Into<String>) -> Self {
        self.proxy_secret = Some(secret.into());
        self
    }

    fn build_config(
        &self,
        projects: &[ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_upstream: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
    ) -> Value {
        let logging = crate::heartbeat::caddy_logging_config();
        let mut routes: Vec<Value> = Vec::new();

        routes.push(wake_wait_route(orchestrator_upstream));

        if let Some(redirect) = crate::caddy::http_to_https_redirect(domain) {
            routes.push(redirect);
        }

        for p in projects {
            // Use container_upstream (direct Docker network) when available,
            // otherwise fall back to host upstream.
            let dial = if p.gatekeeper { &p.upstream } else { p.container_upstream.as_deref().unwrap_or(&p.upstream) };

            // Custom routes come first: path-based and subdomain-based (sorted by
            // priority within this project). They must precede the catch-all host route.
            let mut sorted_custom: Vec<_> = p.custom_routes.iter().collect();
            sorted_custom.sort_by_key(|cr| cr.priority);
            for cr in &sorted_custom {
                match cr.route_type.as_str() {
                    "path" => {
                        let mut hosts = vec![p.subdomain_host.clone()];
                        if let Some(ref cd) = p.custom_domain {
                            hosts.push(cd.clone());
                        }
                        let path = cr.path.as_deref().unwrap_or("/");
                        // No subroute wrapper — use handle_response to catch 502/503/504
                        // and proxy to the orchestrator for auto-wake
                        let fallback = wake_fallback_handle(orchestrator_upstream);
                        routes.push(json!({
                            "match": [{ "host": hosts, "path": [path] }],
                            "handle": [{
                                "handler": "reverse_proxy",
                                "upstreams": [{ "dial": &cr.upstream }],
                                "handle_response": fallback
                            }]
                        }));
                    }
                    "subdomain" | "alias" => {
                        let alias = cr.subdomain.as_deref().unwrap_or("");
                        let mut hosts = vec![format!("{}.{}", alias, p.subdomain_host)];
                        if let Some(ref cd) = p.custom_domain {
                            hosts.push(format!("{}.{}", alias, cd));
                        }
                        if cr.route_type == "alias" {
                            hosts.push(format!("{}.{}", alias, domain));
                        }
                        // Add handle_response for auto-wake when upstream is down
                        let fallback = wake_fallback_handle(orchestrator_upstream);
                        routes.push(json!({
                            "match": [{ "host": hosts }],
                            "handle": [{
                                "handler": "reverse_proxy",
                                "upstreams": [{ "dial": &cr.upstream }],
                                "handle_response": fallback
                            }]
                        }));
                    }
                    _ => {}
                }
            }

            // Subdomain route: {project_id}.{domain} → upstream
            let fallback = wake_fallback_handle(orchestrator_upstream);
            let mut handle = json!({
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": dial }],
                "handle_response": fallback
            });
            if p.upstream_tls && !self.ca_cert_path.is_empty() {
                handle["transport"] = json!({
                    "protocol": "http",
                    "tls": {
                        "server_name": "agent",
                        "root_ca_pem_files": [&self.ca_cert_path]
                    }
                });
                // Preserve original Host header — Caddy 2.11+ auto-rewrites Host
                // to the upstream address when TLS is enabled on the transport.
                handle["headers"] = json!({
                    "request": {
                        "set": { "Host": ["{http.request.host}"] }
                    }
                });
            }
            routes.push(json!({
                "match": [{ "host": [&p.subdomain_host] }],
                "handle": [handle]
            }));

            // Custom domain route + www redirect
            if let Some(cd) = &p.custom_domain {
                if let Some(ref rewrite) = p.host_rewrite {
                    // Sleeping custom domain: proxy to orchestrator waker with Host rewrite
                    let (www_host, _canonical) = match cd.strip_prefix("www.") {
                        Some(rest) => (rest.to_string(), cd.clone()),
                        None => (format!("www.{}", cd), cd.clone()),
                    };

                    routes.push(json!({
                        "match": [{ "host": [cd] }],
                        "handle": [{
                            "handler": "reverse_proxy",
                            "upstreams": [{ "dial": orchestrator_upstream }],
                            "headers": {
                                "request": {
                                    "set": { "Host": [rewrite] }
                                }
                            }
                        }]
                    }));

                    // Www variant also wakes (no redirect while sleeping)
                    routes.push(json!({
                        "match": [{ "host": [www_host] }],
                        "handle": [{
                            "handler": "reverse_proxy",
                            "upstreams": [{ "dial": orchestrator_upstream }],
                            "headers": {
                                "request": {
                                    "set": { "Host": [rewrite] }
                                }
                            }
                        }]
                    }));
                } else {
                    // Running custom domain: proxy to container with 502 fallback
                    let cd_fallback = wake_fallback_handle(orchestrator_upstream);
                    let mut cd_handle = json!({
                        "handler": "reverse_proxy",
                        "upstreams": [{ "dial": dial }],
                        "handle_response": cd_fallback
                    });
                    if p.upstream_tls && !self.ca_cert_path.is_empty() {
                        cd_handle["transport"] = json!({
                            "protocol": "http",
                            "tls": {
                                "server_name": "agent",
                                "root_ca_pem_files": [&self.ca_cert_path]
                            }
                        });
                        // Preserve original Host header — Caddy 2.11+ auto-rewrites Host
                        // to the upstream address when TLS is enabled on the transport.
                        cd_handle["headers"] = json!({
                            "request": {
                                "set": { "Host": ["{http.request.host}"] }
                            }
                        });
                    }
                    routes.push(json!({
                        "match": [{ "host": [cd] }],
                        "handle": [cd_handle]
                    }));

                    // www redirect: if custom_domain is "app.example.com",
                    // redirect "www.app.example.com" → "https://app.example.com{uri}"
                    // If custom_domain is "www.app.example.com",
                    // redirect "app.example.com" → "https://www.app.example.com{uri}"
                    let (redirect_from, canonical) = if let Some(bare) = cd.strip_prefix("www.") {
                        (bare.to_string(), cd.clone())
                    } else {
                        (format!("www.{}", cd), cd.clone())
                    };

                    routes.push(json!({
                        "match": [{ "host": [redirect_from] }],
                        "handle": [{
                            "handler": "static_response",
                            "status_code": 301,
                            "headers": {
                                "Location": [format!("https://{}{{uri}}", canonical)]
                            }
                        }]
                    }));
                }
            }
        }

        // /caddy/ask route — reachable by Caddy internally for On-Demand TLS validation
        routes.push(json!({
            "match": [{ "path": ["/caddy/ask"] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        }));

        // Apex hosts (current + previous during grace) → the landing page handler.
        let mut apex_hosts = vec![domain.to_string()];
        if let Some(prev) = previous_domain {
            apex_hosts.push(prev.to_string());
        }
        routes.push(json!({
            "match": [{ "host": apex_hosts }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        }));

        // Dashboard host: everything goes to the orchestrator, which routes API paths
        // itself and proxies the rest to the dashboard SPA.
        let dashboard_host = format!("{}.{}", dashboard_subdomain, domain);
        routes.push(json!({
            "match": [{ "host": [dashboard_host] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        }));

        // Poke subdomain: only /internal/* routes (wake-report endpoint)
        let poke_host = format!("{}.{}", poke_subdomain, domain);
        routes.push(json!({
            "match": [{ "host": [poke_host], "path": ["/internal/*"] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        }));

        // Catch-all wildcard for sleeping/unknown apps → waker
        routes.push(json!({
            "match": [{ "host": [format!("*.{}", domain)] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        }));

        // Previous domain during the grace window: same platform routes.
        let mut error_hosts = vec![format!("*.{}", domain)];
        if let Some(prev) = previous_domain {
            if let Some(redirect) = http_to_https_redirect(prev) {
                routes.push(redirect);
            }
            routes.push(json!({
                "match": [{ "host": [format!("{}.{}", dashboard_subdomain, prev)] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": orchestrator_upstream }]
                }]
            }));
            routes.push(json!({
                "match": [{ "host": [format!("{}.{}", poke_subdomain, prev)], "path": ["/internal/*"] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": orchestrator_upstream }]
                }]
            }));
            routes.push(json!({
                "match": [{ "host": [format!("*.{}", prev)] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": orchestrator_upstream }]
                }]
            }));
            error_hosts.push(format!("*.{}", prev));
        }

        crate::caddy::add_edge_compression(&mut routes);

        // Error handler for app subdomains
        let mut error_route_list = vec![json!({
            "match": [{ "host": error_hosts }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        })];
        crate::caddy::add_edge_compression(&mut error_route_list);
        let error_routes = json!({ "routes": error_route_list });

        json!({
            "logging": logging["logging"],
            "apps": {
                "http": {
                    "servers": {
                        "srv0": {
                            "listen": [":80", ":443"],
                            "routes": routes,
                            "errors": error_routes,
                            "logs": {}
                        }
                    }
                },
                "tls": {
                    "automation": {
                        "on_demand": {
                            "permission": {
                                "endpoint": format!("http://{}/caddy/ask", orchestrator_upstream),
                                "module": "http"
                            }
                        },
                        "policies": [
                            {
                                "subjects": ["localhost", "*.localhost"],
                                "issuers": [{
                                    "module": "internal"
                                }]
                            },
                            {
                                "on_demand": true
                            }
                        ]
                    }
                }
            }
        })
    }
}

#[async_trait]
impl RoutingProvider for MasterProxyRouter {
    fn routing_mode(&self) -> RoutingMode {
        RoutingMode::MasterProxy
    }

    async fn sync_routes(
        &self,
        projects: &[ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_upstream: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
        _sync_dns: bool,
    ) -> anyhow::Result<()> {
        let mut config = self.build_config(
            projects,
            domain,
            previous_domain,
            orchestrator_upstream,
            dashboard_subdomain,
            poke_subdomain,
        );

        tracing::info!(route_count = projects.len(), "syncing caddy config (master proxy)");
        tracing::debug!(config = %serde_json::to_string_pretty(&config).unwrap_or_default(), "caddy config payload");

        if let Some(secret) = &self.proxy_secret {
            inject_proxy_secret_header(&mut config, orchestrator_upstream, secret);
        }

        let resp = self.caddy.load(&config).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("caddy /load failed ({}): {}", status, body);
        }

        tracing::info!("caddy config loaded successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dashboard host routes to the orchestrator only — API/SPA splitting happens
    /// inside the orchestrator, so its caddy route must carry no path matcher.
    #[test]
    fn dashboard_host_is_a_single_proxy_to_the_orchestrator() {
        let router = MasterProxyRouter::new(CaddyClient::new("http://127.0.0.1:1"), String::new());
        let config = router.build_config(&[], "example.com", None, "litebin-orchestrator:5080", "l8bin", "poke");
        let routes = config["apps"]["http"]["servers"]["srv0"]["routes"].as_array().unwrap();

        let dashboard = routes
            .iter()
            .find(|r| r["match"][0]["host"].as_array().is_some_and(|h| h.contains(&json!("l8bin.example.com"))))
            .expect("dashboard host route exists");

        assert_eq!(dashboard["handle"][0]["handler"], "encode");
        assert_eq!(dashboard["handle"][1]["handler"], "reverse_proxy");
        assert_eq!(dashboard["handle"][1]["upstreams"][0]["dial"], "litebin-orchestrator:5080");
        assert!(dashboard["handle"][1].get("subroute").is_none(), "no subroute split");
        assert!(dashboard["match"][0].get("path").is_none(), "no path matcher");
    }

    /// Every proxy route starts with an encode handler; redirects stay bare.
    #[test]
    fn proxy_routes_are_wrapped_by_edge_compression() {
        let router = MasterProxyRouter::new(CaddyClient::new("http://127.0.0.1:1"), String::new());
        let config = router.build_config(&[], "example.com", None, "litebin-orchestrator:5080", "l8bin", "poke");
        let routes = config["apps"]["http"]["servers"]["srv0"]["routes"].as_array().unwrap();
        let mut proxied = 0;

        for route in routes {
            let Some(handles) = route["handle"].as_array() else { continue };
            if !handles.iter().any(|h| h["handler"] == "reverse_proxy") {
                continue;
            }
            proxied += 1;
            assert_eq!(handles[0]["handler"], "encode", "proxy route must start with encode");
            assert!(handles[0]["encodings"].get("gzip").is_some(), "gzip offered");
            assert!(handles[0]["encodings"].get("zstd").is_some(), "zstd offered");
            assert_eq!(handles[0]["prefer"][0], "zstd", "zstd preferred");
        }

        assert!(proxied > 0, "config contains proxy routes");
        let error_route = &config["apps"]["http"]["servers"]["srv0"]["errors"]["routes"][0];
        assert_eq!(error_route["handle"][0]["handler"], "encode", "error routes compress too");
    }

    /// A running custom domain's www variant gets a 301 to the canonical host,
    /// preserving the `{uri}` placeholder in the Location header.
    #[test]
    fn www_redirect_location_keeps_uri_placeholder() {
        let router = MasterProxyRouter::new(CaddyClient::new("http://127.0.0.1:1"), String::new());
        let project = ProjectRoute {
            project_id: "app".into(),
            upstream: "litebin-app:80".into(),
            subdomain_host: "app.example.com".into(),
            custom_domain: Some("app.customer.com".into()),
            node_id: None,
            node_public_ip: None,
            host_rewrite: None,
            upstream_tls: false,
            container_upstream: None,
            gatekeeper: false,
            custom_routes: vec![],
        };
        let config = router.build_config(&[project], "example.com", None, "litebin-orchestrator:5080", "l8bin", "poke");
        let routes = config["apps"]["http"]["servers"]["srv0"]["routes"].as_array().unwrap();

        let redirect = routes
            .iter()
            .find(|r| r["match"][0]["host"].as_array().is_some_and(|h| h.contains(&json!("www.app.customer.com"))))
            .expect("www redirect route exists");

        assert_eq!(redirect["handle"][0]["handler"], "static_response");
        assert_eq!(redirect["handle"][0]["status_code"], 301);
        assert_eq!(redirect["handle"][0]["headers"]["Location"][0], "https://app.customer.com{uri}");
    }

    /// The master's Caddy takes a demo host to the orchestrator's gatekeeper even
    /// when the project has a container upstream; every other project goes to its
    /// container when it has one.
    #[test]
    fn gatekeeper_routes_dial_the_orchestrator_not_the_container() {
        let router = MasterProxyRouter::new(CaddyClient::new("http://127.0.0.1:1"), String::new());
        let route = |id: &str, gatekeeper: bool| ProjectRoute {
            project_id: id.into(),
            upstream: "litebin-orchestrator:5080".into(),
            subdomain_host: format!("{id}.example.com"),
            custom_domain: None,
            node_id: Some("node-1".into()),
            node_public_ip: None,
            host_rewrite: None,
            upstream_tls: false,
            container_upstream: Some(format!("litebin-{id}.web:80")),
            gatekeeper,
            custom_routes: vec![],
        };
        let config = router.build_config(
            &[route("plain-app", false), route("myapp-edit-1a2b", true)],
            "example.com",
            None,
            "litebin-orchestrator:5080",
            "l8bin",
            "poke",
        );
        let routes = config["apps"]["http"]["servers"]["srv0"]["routes"].as_array().unwrap();
        let dial = |host: &str| {
            routes
                .iter()
                .find(|r| r["match"][0]["host"] == json!([host]))
                .unwrap_or_else(|| panic!("route for {host} exists"))["handle"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["handler"] == "reverse_proxy")
                .unwrap()["upstreams"][0]["dial"]
                .clone()
        };

        assert_eq!(dial("plain-app.example.com"), "litebin-plain-app.web:80");
        assert_eq!(dial("myapp-edit-1a2b.example.com"), "litebin-orchestrator:5080");
    }

    #[test]
    fn injects_proxy_secret_only_on_orchestrator_upstreams() {
        let router = MasterProxyRouter::new(CaddyClient::new("http://127.0.0.1:2019"), String::new());
        let project = ProjectRoute {
            project_id: "plain-app".into(),
            upstream: "litebin-orchestrator:5080".into(),
            subdomain_host: "plain-app.example.com".into(),
            custom_domain: None,
            node_id: Some("local".into()),
            node_public_ip: None,
            host_rewrite: None,
            upstream_tls: false,
            container_upstream: Some("litebin-plain-app:80".into()),
            gatekeeper: false,
            custom_routes: vec![],
        };
        let mut config =
            router.build_config(&[project], "example.com", None, "litebin-orchestrator:5080", "l8bin", "poke");
        inject_proxy_secret_header(&mut config, "litebin-orchestrator:5080", "secret-123");

        let routes = config["apps"]["http"]["servers"]["srv0"]["routes"].as_array().unwrap();
        let proxy_for = |host: &str| {
            routes.iter().find(|r| r["match"][0]["host"] == json!([host])).unwrap()["handle"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["handler"] == "reverse_proxy")
                .unwrap()
        };

        assert_eq!(
            proxy_for("l8bin.example.com")["headers"]["request"]["set"][PROXY_SECRET_HEADER],
            json!(["secret-123"])
        );
        assert!(
            proxy_for("plain-app.example.com").get("headers").is_none(),
            "app upstreams must never receive the orchestrator proxy secret"
        );
    }
}
