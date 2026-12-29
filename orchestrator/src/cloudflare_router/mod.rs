pub(crate) mod agent_push;
mod caddy_config;
pub(crate) mod dns;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use litebin_common::routing::{ProjectRoute, RoutingProvider};
use litebin_common::types::RoutingMode;
use sqlx::SqlitePool;

use litebin_common::caddy::CaddyClient;
use litebin_common::cloudflare::CloudflareClient;

use crate::config::Config;

pub use agent_push::push_project_meta_to_agent;

/// Routes traffic via Cloudflare DNS records pointing to each node's public IP.
/// Each node runs its own Caddy for TLS termination and reverse proxy.
pub struct CloudflareDnsRouter {
    pub(super) cloudflare: CloudflareClient,
    pub(super) master_caddy: CaddyClient,
    pub(super) node_clients: Arc<DashMap<String, Arc<reqwest::Client>>>,
    pub(super) db: SqlitePool,
    pub(super) config: Arc<Config>,
    pub(super) proxy_secret: Option<String>,
}

impl CloudflareDnsRouter {
    pub fn new(
        cloudflare: CloudflareClient,
        master_caddy: CaddyClient,
        node_clients: Arc<DashMap<String, Arc<reqwest::Client>>>,
        db: SqlitePool,
        config: Arc<Config>,
    ) -> Self {
        Self { cloudflare, master_caddy, node_clients, db, config, proxy_secret: None }
    }

    pub fn with_proxy_secret(mut self, secret: impl Into<String>) -> Self {
        self.proxy_secret = Some(secret.into());
        self
    }
}

#[async_trait]
impl RoutingProvider for CloudflareDnsRouter {
    fn routing_mode(&self) -> RoutingMode {
        RoutingMode::CloudflareDns
    }

    async fn sync_dns_only(
        &self,
        projects: &[ProjectRoute],
        domain: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
        force: bool,
    ) -> anyhow::Result<litebin_common::routing::DnsSyncResult> {
        self.sync_dns(projects, domain, dashboard_subdomain, poke_subdomain, force).await
    }

    async fn sync_routes(
        &self,
        projects: &[ProjectRoute],
        domain: &str,
        previous_domain: Option<&str>,
        orchestrator_upstream: &str,
        dashboard_subdomain: &str,
        poke_subdomain: &str,
        sync_dns: bool,
    ) -> anyhow::Result<()> {
        tracing::info!(route_count = projects.len(), "syncing routes (cloudflare_dns mode)");

        // Group projects by node; previous-domain duplicates ride the same list.
        let mut by_node: HashMap<String, Vec<&ProjectRoute>> = HashMap::new();
        for p in projects {
            let node_key = p.node_id.clone().unwrap_or_else(|| "local".to_string());
            by_node.entry(node_key).or_default().push(p);
        }

        // Master Caddy — local projects + dashboard/API
        let local_projects = by_node.get("local").cloned().unwrap_or_default();
        let mut master_config = Self::build_master_caddy_config(
            &local_projects,
            domain,
            previous_domain,
            orchestrator_upstream,
            dashboard_subdomain,
            poke_subdomain,
        );
        if let Some(secret) = &self.proxy_secret {
            litebin_common::routing::inject_proxy_secret_header(&mut master_config, orchestrator_upstream, secret);
        }

        let resp = self.master_caddy.load(&master_config).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("master caddy /load failed ({status}): {body}");
        }
        tracing::info!(local_count = local_projects.len(), "master caddy config loaded");

        // Agent Caddys — include nodes with no active routes so stale
        // project/custom-domain routes are removed when a project becomes background.
        let remote_node_ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM nodes WHERE id != 'local' AND status != 'decommissioned'")
                .fetch_all(&self.db)
                .await?;
        for node_id in remote_node_ids {
            let agent_projects = by_node.get(&node_id).cloned().unwrap_or_default();

            let agent_config = Self::build_agent_caddy_config(
                &agent_projects,
                domain,
                previous_domain,
                &self.config.public_ip, // orchestrator reachable for /caddy/ask
            );

            tracing::info!(node_id, routes = agent_projects.len(), "pushing caddy config to node");
            if let Err(e) = self.push_agent_caddy(&node_id, &agent_config).await {
                tracing::warn!(node_id, error = %e, "failed to push caddy config to agent");
            }

            // Push project metadata (auto_start_enabled flags) to agent
            push_project_meta_to_agent(&node_id, &self.db, &self.node_clients, &self.config).await;
        }

        // Cloudflare DNS sync (skip for periodic checks where nothing changed)
        if sync_dns {
            match self.sync_dns(projects, domain, dashboard_subdomain, poke_subdomain, false).await {
                Ok(r) => tracing::info!(
                    created = r.created,
                    repointed = r.repointed,
                    deleted = r.deleted,
                    errors = r.errors,
                    "DNS sync done"
                ),
                Err(e) => tracing::warn!(error = %e, "DNS sync failed"),
            }
        }

        Ok(())
    }
}
