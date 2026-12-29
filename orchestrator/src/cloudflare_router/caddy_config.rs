use litebin_common::caddy::{add_edge_compression, http_to_https_redirect};
use litebin_common::routing::{ProjectRoute, wake_fallback_handle, wake_wait_route};
use serde_json::{Value, json};

use super::CloudflareDnsRouter;

impl CloudflareDnsRouter {
    /// Build Caddy config for the master node (local projects + dashboard/API).
    pub(super) fn build_master_caddy_config(
        local_projects: &[&ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_upstream: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
    ) -> Value {
        let logging = litebin_common::heartbeat::caddy_logging_config();
        let mut routes: Vec<Value> = Vec::new();
        routes.push(wake_wait_route(orchestrator_upstream));

        if let Some(redirect) = http_to_https_redirect(domain) {
            routes.push(redirect);
        }

        for p in local_projects {
            // Custom routes: path-based and subdomain-based (sorted by priority within
            // this project). Must come BEFORE the catch-all host route.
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
                        // Use handle_response to catch 502/503/504 and proxy
                        // to orchestrator for auto-wake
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

            // Catch-all subdomain route
            let subdomain_fallback = wake_fallback_handle(orchestrator_upstream);
            routes.push(json!({
                "match": [{ "host": [p.subdomain_host] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": p.upstream }],
                    "handle_response": subdomain_fallback
                }]
            }));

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
                    routes.push(json!({
                        "match": [{ "host": [cd] }],
                        "handle": [{
                            "handler": "reverse_proxy",
                            "upstreams": [{ "dial": p.upstream }],
                            "handle_response": cd_fallback
                        }]
                    }));

                    let (redirect_from, canonical) = match cd.strip_prefix("www.") {
                        Some(rest) => (rest.to_string(), cd.clone()),
                        None => (format!("www.{}", cd), cd.clone()),
                    };
                    routes.push(json!({
                        "match": [{ "host": [redirect_from] }],
                        "handle": [{
                            "handler": "static_response",
                            "status_code": 301,
                            "headers": { "Location": [format!("https://{}{{uri}}", canonical)] }
                        }]
                    }));
                }
            }
        }

        // Caddy ask endpoint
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

        // Catch-all for sleeping local apps → waker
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

        add_edge_compression(&mut routes);

        let mut error_route_list = vec![json!({
            "match": [{ "host": error_hosts }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": orchestrator_upstream }]
            }]
        })];
        add_edge_compression(&mut error_route_list);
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
                            { "subjects": ["localhost", "*.localhost"], "issuers": [{ "module": "internal" }] },
                            { "on_demand": true }
                        ]
                    }
                }
            }
        })
    }

    /// Build Caddy config for an agent node (only its projects + wake catch-all).
    pub(super) fn build_agent_caddy_config(
        agent_projects: &[&ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_url: &str,
    ) -> Value {
        let mut routes: Vec<Value> = Vec::new();
        routes.push(wake_wait_route("litebin-agent:8444"));

        if let Some(redirect) = http_to_https_redirect(domain) {
            routes.push(redirect);
        }

        for p in agent_projects {
            // Only create subdomain route for running projects.
            // Sleeping projects rely on the catch-all *.{domain} → agent wake handler.
            if p.host_rewrite.is_none() {
                let dial = p.container_upstream.as_deref().unwrap_or(&p.upstream);
                routes.push(json!({
                    "match": [{ "host": [p.subdomain_host] }],
                    "handle": [{
                        "handler": "reverse_proxy",
                        "upstreams": [{ "dial": dial }],
                        "handle_response": wake_fallback_handle("litebin-agent:8444")
                    }]
                }));
            }

            if let Some(cd) = &p.custom_domain {
                if let Some(ref rewrite) = p.host_rewrite {
                    // Sleeping custom domain: proxy to agent internal wake server with Host rewrite
                    let agent_wake = "litebin-agent:8444".to_string();
                    let (www_host, _canonical) = match cd.strip_prefix("www.") {
                        Some(rest) => (rest.to_string(), cd.clone()),
                        None => (format!("www.{}", cd), cd.clone()),
                    };

                    routes.push(json!({
                        "match": [{ "host": [cd] }],
                        "handle": [{
                            "handler": "reverse_proxy",
                            "upstreams": [{ "dial": agent_wake }],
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
                            "upstreams": [{ "dial": agent_wake }],
                            "headers": {
                                "request": {
                                    "set": { "Host": [rewrite] }
                                }
                            }
                        }]
                    }));
                } else {
                    // Running custom domain: proxy to container
                    let dial = p.container_upstream.as_deref().unwrap_or(&p.upstream);
                    routes.push(json!({
                        "match": [{ "host": [cd] }],
                        "handle": [{
                            "handler": "reverse_proxy",
                            "upstreams": [{ "dial": dial }],
                            "handle_response": wake_fallback_handle("litebin-agent:8444")
                        }]
                    }));

                    let (redirect_from, canonical) = match cd.strip_prefix("www.") {
                        Some(rest) => (rest.to_string(), cd.clone()),
                        None => (format!("www.{}", cd), cd.clone()),
                    };
                    routes.push(json!({
                        "match": [{ "host": [redirect_from] }],
                        "handle": [{
                            "handler": "static_response",
                            "status_code": 301,
                            "headers": { "Location": [format!("https://{}{{uri}}", canonical)] }
                        }]
                    }));
                }
            }

            // Custom routes for agent (only for running projects)
            if p.host_rewrite.is_none() {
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
                            // Use handle_response to catch 502/503/504 and proxy
                            // to agent wake server for auto-wake
                            let agent_fallback = wake_fallback_handle("litebin-agent:8444");
                            routes.push(json!({
                                "match": [{ "host": hosts, "path": [path] }],
                                "handle": [{
                                    "handler": "reverse_proxy",
                                    "upstreams": [{ "dial": &cr.upstream }],
                                    "handle_response": agent_fallback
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
                            let agent_fallback = wake_fallback_handle("litebin-agent:8444");
                            routes.push(json!({
                                "match": [{ "host": hosts }],
                                "handle": [{
                                    "handler": "reverse_proxy",
                                    "upstreams": [{ "dial": &cr.upstream }],
                                    "handle_response": agent_fallback
                                }]
                            }));
                        }
                        _ => {}
                    }
                }
            }
        }

        // Catch-all for sleeping apps on this agent → agent internal wake server
        routes.push(json!({
            "match": [{ "host": [format!("*.{}", domain)] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": "litebin-agent:8444" }]
            }]
        }));

        let mut error_hosts = vec![format!("*.{}", domain)];
        if let Some(prev) = previous_domain {
            if let Some(redirect) = http_to_https_redirect(prev) {
                routes.push(redirect);
            }
            routes.push(json!({
                "match": [{ "host": [format!("*.{}", prev)] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": "litebin-agent:8444" }]
                }]
            }));
            error_hosts.push(format!("*.{}", prev));
        }

        add_edge_compression(&mut routes);

        let mut error_route_list = vec![json!({
            "match": [{ "host": error_hosts }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": "litebin-agent:8444" }]
            }]
        })];
        add_edge_compression(&mut error_route_list);
        let error_routes = json!({ "routes": error_route_list });

        let ask_endpoint = if orchestrator_url.is_empty() {
            // Fallback: use agent's own permission endpoint (Docker network)
            "http://litebin-agent:8444/internal/caddy-ask".to_string()
        } else {
            format!("http://{}/caddy/ask", orchestrator_url)
        };

        let logging = litebin_common::heartbeat::caddy_logging_config();

        json!({
            // Kept for agents that predate `CaddyClient::load`: they pass this config
            // to Caddy as is, and without it Caddy would only answer on its own localhost.
            "admin": { "listen": "0.0.0.0:2019" },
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
                                "endpoint": ask_endpoint,
                                "module": "http"
                            }
                        },
                        "policies": [{ "on_demand": true }]
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same contract as MasterProxyRouter: dashboard host → single orchestrator proxy.
    #[test]
    fn master_config_dashboard_host_is_a_single_proxy_to_the_orchestrator() {
        let config = CloudflareDnsRouter::build_master_caddy_config(
            &[],
            "example.com",
            None,
            "litebin-orchestrator:5080",
            "l8bin",
            "poke",
        );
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

    /// Agents that predate the socket forward this config unchanged; without an
    /// admin address Caddy falls back to its own localhost and they lose it.
    #[test]
    fn agent_config_keeps_an_admin_address_for_older_agents() {
        let agent = CloudflareDnsRouter::build_agent_caddy_config(&[], "example.com", None, "203.0.113.1");
        assert_eq!(agent["admin"]["listen"], "0.0.0.0:2019");
    }

    /// Every proxy route in both node configs starts with an encode handler.
    #[test]
    fn master_and_agent_proxy_routes_are_wrapped_by_edge_compression() {
        let master = CloudflareDnsRouter::build_master_caddy_config(
            &[],
            "example.com",
            None,
            "litebin-orchestrator:5080",
            "l8bin",
            "poke",
        );
        let agent = CloudflareDnsRouter::build_agent_caddy_config(&[], "example.com", None, "203.0.113.1");

        for config in [&master, &agent] {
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
            let error_handles = error_route["handle"].as_array().unwrap();
            assert_eq!(error_handles[0]["handler"], "encode", "error routes compress too");
        }
    }

    /// A demo host on a node: the master never dials its container — visitors go
    /// through the gatekeeper — while the node's own Caddy takes the orchestrator's
    /// forwarded request to that container.
    #[test]
    fn demo_routes_dial_the_container_only_on_the_node() {
        let route = ProjectRoute {
            project_id: "myapp-edit-1a2b".into(),
            upstream: "litebin-orchestrator:5080".into(),
            subdomain_host: "myapp-edit-1a2b.example.com".into(),
            custom_domain: None,
            node_id: Some("node-1".into()),
            node_public_ip: Some("203.0.113.10".into()),
            host_rewrite: None,
            upstream_tls: false,
            container_upstream: Some("litebin-myapp-edit-1a2b.web:80".into()),
            gatekeeper: true,
            custom_routes: vec![],
        };
        let dial = |config: &Value| {
            config["apps"]["http"]["servers"]["srv0"]["routes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["match"][0]["host"] == json!(["myapp-edit-1a2b.example.com"]))
                .expect("route for the demo host exists")["handle"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["handler"] == "reverse_proxy")
                .unwrap()["upstreams"][0]["dial"]
                .clone()
        };

        let node = CloudflareDnsRouter::build_agent_caddy_config(&[&route], "example.com", None, "203.0.113.1");
        assert_eq!(dial(&node), "litebin-myapp-edit-1a2b.web:80");

        let master = CloudflareDnsRouter::build_master_caddy_config(
            &[&route],
            "example.com",
            None,
            "litebin-orchestrator:5080",
            "l8bin",
            "poke",
        );
        assert_eq!(dial(&master), "litebin-orchestrator:5080");
    }
}
