//! Gets a project's certificate before its first visitor needs it.
//!
//! Caddy requests a certificate during the first TLS handshake for a host, so whoever
//! opens a new app first waits for it. We make that handshake ourselves: when the CLI starts
//! to build, or when a deploy arrives from something that doesn't tell us earlier. If the
//! certificate already exists, the handshake just succeeds.
//!
//! Everything runs in the background: HTTPS never delays or fails a deploy.

use std::collections::HashSet;
use std::net::{IpAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use litebin_common::types::{ProjectStatus, RoutingMode};
use serde::Serialize;

use crate::AppState;
use crate::db::models::Project;

/// How long to wait for a certificate. Caddy keeps retrying on its own after that.
const CERTIFICATE_MAX: Duration = Duration::from_secs(180);
/// Pause before trying again when Caddy closed the connection, which it does on every
/// route change, or refused, which a node does until it knows a custom domain.
const HANDSHAKE_RETRY: Duration = Duration::from_secs(3);
const HANDSHAKE_ATTEMPTS: usize = 20;
/// Let's Encrypt blocks a hostname for an hour after 5 failed checks, and one failed
/// request uses 2 of them.
const FAILED_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// How long an answer about missing DNS stands before a status request checks again.
const DNS_RECHECK: Duration = Duration::from_secs(15);
/// A record we just created needs a moment to be served. Asking too early makes
/// resolvers remember that it doesn't exist.
const NEW_RECORD_DELAY: Duration = Duration::from_secs(5);
/// Longest deploy to wait for when a certificate has to follow the route.
const DEPLOY_MAX: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HttpsStatus {
    /// The certificate is in place.
    Ready,
    /// The certificate is on its way.
    Pending,
    /// The host doesn't lead here, so no certificate was requested.
    Dns {
        /// Address the A record needs. Null when this server doesn't know its public IP.
        expected_ip: Option<String>,
        /// Where the host points now. Empty when it has no record.
        found_ips: Vec<String>,
    },
    /// The request failed. The next visit or a later deploy tries again.
    Failed,
    /// Nothing to set up: a background project, a localhost domain, or no node yet.
    None,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HttpsResponse {
    pub host: Option<String>,
    #[serde(flatten)]
    pub https: HttpsStatus,
}

/// Last known status per host.
pub type HttpsChecks = Arc<DashMap<String, (HttpsStatus, Instant)>>;

/// What a certificate request for a project needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    project_id: String,
    host: String,
    /// The node whose Caddy answers for this host. `None` is this server.
    remote: Option<RemoteNode>,
    custom_domain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteNode {
    id: String,
    public_ip: String,
}

/// Start getting the certificate for a project, unless that is already under way.
/// `chosen_node` is where a project without a node is about to be deployed.
pub async fn prepare(state: &AppState, project_id: &str, chosen_node: Option<&str>) {
    match target(state, project_id, chosen_node).await {
        Ok(Some(target)) => start(state, target),
        Ok(None) => {}
        Err(e) => tracing::warn!(project_id, error = %e, "https: failed to read the project"),
    }
}

/// Current status, checking first if there is no recent answer.
pub async fn status(state: &AppState, project_id: &str) -> Result<HttpsResponse, sqlx::Error> {
    let Some(target) = target(state, project_id, None).await? else {
        return Ok(HttpsResponse { host: None, https: HttpsStatus::None });
    };
    let host = target.host.clone();
    let stale = state.https_checks.get(&host).is_none_or(|entry| {
        let (status, at) = entry.value();
        matches!(status, HttpsStatus::Dns { .. }) && at.elapsed() >= DNS_RECHECK
    });
    if stale {
        start(state, target);
    }
    let https = state.https_checks.get(&host).map_or(HttpsStatus::Pending, |entry| entry.0.clone());
    Ok(HttpsResponse { host: Some(host), https })
}

fn start(state: &AppState, target: Target) {
    if !claim(&state.https_checks, &target.host) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let Some(status) = obtain(&state, &target).await else {
            state.https_checks.remove(&target.host);
            return;
        };
        tracing::info!(
            project_id = %target.project_id,
            host = %target.host,
            status = ?status,
            took_ms = started.elapsed().as_millis(),
            "https: checked"
        );
        state.https_checks.insert(target.host, (status, Instant::now()));
    });
}

/// Mark a host as in progress. False if it already is, or failed too recently.
fn claim(checks: &DashMap<String, (HttpsStatus, Instant)>, host: &str) -> bool {
    let pending = (HttpsStatus::Pending, Instant::now());
    match checks.entry(host.to_string()) {
        Entry::Vacant(entry) => {
            entry.insert(pending);
            true
        }
        Entry::Occupied(mut entry) => {
            let (status, at) = entry.get();
            let busy = match status {
                HttpsStatus::Pending => true,
                HttpsStatus::Failed => at.elapsed() < FAILED_COOLDOWN,
                _ => false,
            };
            if !busy {
                entry.insert(pending);
            }
            !busy
        }
    }
}

/// `None` when the project has no certificate to prepare.
async fn target(state: &AppState, project_id: &str, chosen_node: Option<&str>) -> Result<Option<Target>, sqlx::Error> {
    let project: Option<Project> =
        sqlx::query_as("SELECT * FROM projects WHERE id = ?").bind(project_id).fetch_optional(&state.db).await?;
    let Some(project) = project.filter(|p| !p.is_background) else { return Ok(None) };

    let custom_domain = project.custom_domain.as_deref().map(str::trim).filter(|d| !d.is_empty());
    let host = match custom_domain {
        Some(domain) => domain.to_string(),
        None => format!("{project_id}.{}", state.platform.domain()),
    };
    if host.ends_with("localhost") {
        return Ok(None);
    }

    // Visitors reach a node directly only in cloudflare_dns mode, and never for a demo.
    let mut remote = None;
    if state.router.read().await.routing_mode() == RoutingMode::CloudflareDns {
        let is_demo: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM demo_config WHERE project_id = ?1) \
             OR EXISTS (SELECT 1 FROM projects WHERE id = ?1 AND demo_parent_id IS NOT NULL)",
        )
        .bind(project_id)
        .fetch_one(&state.db)
        .await?;
        match project.node_id.as_deref() {
            _ if is_demo => {}
            Some("local") => {}
            None if chosen_node == Some("local") => {}
            Some(node_id) => {
                let ip: Option<String> = sqlx::query_scalar("SELECT public_ip FROM nodes WHERE id = ?")
                    .bind(node_id)
                    .fetch_optional(&state.db)
                    .await?
                    .flatten();
                let Some(public_ip) = ip.filter(|ip| !ip.is_empty()) else { return Ok(None) };
                remote = Some(RemoteNode { id: node_id.to_string(), public_ip });
            }
            // Its DNS record and the node's own permission check both follow the stored node,
            // so an app that is new on a node waits for the deploy.
            None => return Ok(None),
        }
    }
    Ok(Some(Target { project_id: project_id.to_string(), host, remote, custom_domain: custom_domain.is_some() }))
}

/// `None` when the deploy ended before a certificate could be requested.
async fn obtain(state: &AppState, target: &Target) -> Option<HttpsStatus> {
    if let Some(problem) = check_dns(state, target).await {
        return Some(problem);
    }

    let address = match &target.remote {
        None => {
            let caddy = std::env::var("CADDY_CONTAINER_NAME").unwrap_or_else(|_| "litebin-caddy".into());
            (caddy, 443)
        }
        Some(node) => {
            // The node only allows certificates for projects it knows.
            crate::cloudflare_router::push_project_meta_to_agent(
                &node.id,
                &state.db,
                &state.node_clients,
                &state.config,
            )
            .await;
            // It learns a custom domain from its route, which comes with the finished deploy.
            if target.custom_domain && !wait_until_running(state, &target.project_id).await {
                return None;
            }
            (node.public_ip.clone(), 443)
        }
    };

    let deadline = Instant::now() + CERTIFICATE_MAX;
    for attempt in 1..=HANDSHAKE_ATTEMPTS {
        let (address, host) = (address.clone(), target.host.clone());
        let result = tokio::task::spawn_blocking(move || handshake(&address, &host, deadline)).await;
        match result {
            Ok(Ok(())) => return Some(HttpsStatus::Ready),
            Ok(Err(e)) => tracing::debug!(host = %target.host, attempt, error = %e, "https: no certificate yet"),
            Err(e) => tracing::warn!(host = %target.host, error = %e, "https: handshake task failed"),
        }
        if Instant::now() + HANDSHAKE_RETRY >= deadline {
            break;
        }
        tokio::time::sleep(HANDSHAKE_RETRY).await;
    }
    Some(HttpsStatus::Failed)
}

async fn wait_until_running(state: &AppState, project_id: &str) -> bool {
    let started = Instant::now();
    while started.elapsed() < DEPLOY_MAX {
        let status: Result<Option<ProjectStatus>, _> = sqlx::query_scalar("SELECT status FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.db)
            .await;
        match status {
            Ok(Some(ProjectStatus::Running)) => return true,
            Ok(None | Some(ProjectStatus::Error)) => return false,
            _ => tokio::time::sleep(HANDSHAKE_RETRY).await,
        }
    }
    false
}

/// TLS handshake with Caddy for `host`. Returns once Caddy has a certificate for it.
fn handshake(address: &(String, u16), host: &str, deadline: Instant) -> anyhow::Result<()> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(litebin_common::tls::crypto_provider()))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate))
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string())?;
    let mut tls = rustls::ClientConnection::new(Arc::new(config), name)?;

    let mut socket = TcpStream::connect((address.0.as_str(), address.1))?;
    let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_secs(1));
    socket.set_read_timeout(Some(remaining))?;
    socket.set_write_timeout(Some(remaining))?;
    while tls.is_handshaking() {
        tls.complete_io(&mut socket)?;
    }
    tls.send_close_notify();
    let _ = tls.complete_io(&mut socket);
    Ok(())
}

/// We only ask whether Caddy has a certificate, and send nothing over the connection.
#[derive(Debug)]
struct AnyCertificate;

impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        litebin_common::tls::crypto_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// `None` if a certificate can be requested. A request for a host that leads somewhere
/// else fails, and repeated failures block the host at Let's Encrypt.
async fn check_dns(state: &AppState, target: &Target) -> Option<HttpsStatus> {
    if !target.custom_domain && ensure_managed_record(state, &target.host).await {
        return None;
    }

    let expected = match &target.remote {
        Some(node) => node.public_ip.clone(),
        None => crate::cloudflare_router::dns::resolved_dns_ip(&state.db, &state.config.public_ip)
            .await
            .unwrap_or_else(|_| state.config.public_ip.clone()),
    };
    let expected = Some(expected).filter(|ip| !ip.is_empty());
    let found = resolve(&target.host).await;

    // Behind a proxy or NAT the public IP never matches. The dashboard's host is known to
    // work, so an app on this server is fine if it leads to the same place.
    let dashboard = if target.remote.is_none() && !leads_here(&found, expected.as_deref(), &HashSet::new()) {
        resolve(&format!("{}.{}", state.platform.dashboard_subdomain(), state.platform.domain())).await
    } else {
        HashSet::new()
    };
    if leads_here(&found, expected.as_deref(), &dashboard) {
        return None;
    }
    let mut found_ips: Vec<String> = found.iter().map(IpAddr::to_string).collect();
    found_ips.sort();
    Some(HttpsStatus::Dns { expected_ip: expected, found_ips })
}

fn leads_here(found: &HashSet<IpAddr>, expected: Option<&str>, dashboard: &HashSet<IpAddr>) -> bool {
    let expected: Option<IpAddr> = expected.and_then(|ip| ip.parse().ok());
    found.iter().any(|ip| Some(*ip) == expected || dashboard.contains(ip))
}

async fn resolve(host: &str) -> HashSet<IpAddr> {
    tokio::net::lookup_host((host, 443)).await.map(|addrs| addrs.map(|a| a.ip()).collect()).unwrap_or_default()
}

/// In cloudflare_dns mode LiteBin manages the record itself. Create it now if it's missing,
/// because the deploy only does that at its end. True if the record is known to be right.
async fn ensure_managed_record(state: &AppState, host: &str) -> bool {
    let router = state.router.read().await.clone();
    if router.routing_mode() != RoutingMode::CloudflareDns {
        return false;
    }
    let domain = state.platform.domain();
    let known = crate::dns_ledger::rows(&state.db).await.is_ok_and(|rows| rows.iter().any(|row| row.name == host));
    if known {
        // It may still point at the node a project was moved from.
        return false;
    }
    let synced = router
        .sync_dns_only(&[], &domain, &state.platform.dashboard_subdomain(), &state.platform.poke_subdomain(), false)
        .await;
    match synced {
        Ok(result) => {
            let ok = result.errors == 0 && !result.conflicts.iter().any(|c| c.name == host);
            if ok && result.created > 0 {
                tokio::time::sleep(NEW_RECORD_DELAY).await;
            }
            ok
        }
        Err(e) => {
            tracing::warn!(host, error = %e, "https: failed to create the DNS record early");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(list: &[&str]) -> HashSet<IpAddr> {
        list.iter().map(|ip| ip.parse().unwrap()).collect()
    }

    #[test]
    fn a_host_leads_here_by_public_ip_or_by_sharing_the_dashboards_address() {
        let none = HashSet::new();
        assert!(leads_here(&ips(&["203.0.113.1"]), Some("203.0.113.1"), &none));
        assert!(leads_here(&ips(&["104.16.0.1", "104.16.0.2"]), Some("203.0.113.1"), &ips(&["104.16.0.2"])));
        assert!(!leads_here(&ips(&["198.51.100.7"]), Some("203.0.113.1"), &none));
        assert!(!leads_here(&none, Some("203.0.113.1"), &none), "no record");
        assert!(!leads_here(&ips(&["198.51.100.7"]), None, &none), "unknown public IP");
    }

    #[test]
    fn one_request_at_a_time_and_none_soon_after_a_failure() {
        let checks = DashMap::new();
        assert!(claim(&checks, "a.example.com"));
        assert!(!claim(&checks, "a.example.com"), "already in progress");
        assert!(claim(&checks, "b.example.com"), "another host is independent");

        checks.insert("a.example.com".into(), (HttpsStatus::Failed, Instant::now()));
        assert!(!claim(&checks, "a.example.com"), "failed a moment ago");

        for done in [HttpsStatus::Ready, HttpsStatus::Dns { expected_ip: None, found_ips: vec![] }] {
            checks.insert("a.example.com".into(), (done, Instant::now()));
            assert!(claim(&checks, "a.example.com"), "a deploy checks again");
        }
    }

    #[test]
    fn the_response_is_flat() {
        let response = HttpsResponse {
            host: Some("a.example.com".into()),
            https: HttpsStatus::Dns { expected_ip: Some("203.0.113.1".into()), found_ips: vec![] },
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({ "host": "a.example.com", "status": "dns", "expected_ip": "203.0.113.1", "found_ips": [] })
        );
    }
}
