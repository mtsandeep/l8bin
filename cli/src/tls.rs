//! TLS client for direct-to-agent uploads.
//!
//! Direct uploads connect to the agent by raw IP on `:443`, but the agent serves
//! a cert signed by the litebin CA with `SAN=DNS:agent` (no IP SAN). Caddy selects
//! certs by SNI, and no SNI is sent for an IP-literal host — so we connect using
//! the hostname `agent` (matching the cert's SAN) and pin it to the node's public
//! IP via reqwest's `resolve`, sending SNI=`agent`. We then trust the CA and skip
//! hostname verification (`litebin_common::tls::NoHostnameVerifier`, as the
//! orchestrator does). The agent CA PEM is handed to the client by the master's
//! `/images/upload-target` broker.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use litebin_common::tls::{NoHostnameVerifier, crypto_provider};

/// The hostname used in the URL / SNI for direct uploads. Matches the agent
/// cert's `SAN=DNS:agent`; pinned to the node's public IP via reqwest `resolve`.
pub const DIRECT_HOST: &str = "agent";

/// Build a reqwest client that connects to `agent` (pinned to `agent_ip:443`),
/// trusts the given CA PEM, and skips hostname verification.
pub fn direct_upload_client(ca_pem: &str, agent_ip: IpAddr) -> Result<reqwest::Client> {
    // Ensure the ring crypto provider is installed (CLI doesn't install one globally).
    let _ = crypto_provider().install_default();

    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca_pem.as_bytes()) {
        root_store.add(cert.context("invalid CA cert in ca_pem")?)?;
    }

    let config = rustls::ClientConfig::builder_with_provider(Arc::new(crypto_provider()))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoHostnameVerifier::new(root_store)))
        .with_no_client_auth();

    let client = crate::http::builder()
        .use_preconfigured_tls(config)
        // Pin the `agent` hostname to the node's public IP so reqwest sends
        // SNI=`agent` (Caddy serves the matching cert) without real DNS.
        .resolve(DIRECT_HOST, SocketAddr::new(agent_ip, 443))
        .timeout(std::time::Duration::from_secs(1800))
        .build()?;

    Ok(client)
}
