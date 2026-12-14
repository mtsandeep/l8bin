use std::collections::HashSet;

use tracing::{debug, warn};

use litebin_common::agent_auth;
use litebin_common::heartbeat;
use litebin_common::sync;

use litebin_agent::AgentState;

/// Background task that tails agent-caddy container logs via Docker,
/// collects unique hosts from access logs,
/// and periodically reports them to the orchestrator.
pub async fn run_activity_reporter(state: AgentState, shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let caddy_container = litebin_common::types::agent_caddy_container_name();

    heartbeat::run_docker_log_tailer(
        state.docker.as_ref().clone(),
        caddy_container,
        std::env::var("FLUSH_INTERVAL_SECS").unwrap_or_else(|_| "60".into()).parse().unwrap_or(60),
        shutdown_rx,
        move |hosts| {
            let state = state.clone();
            async move {
                report_hosts_to_master(&state, hosts).await;
            }
        },
    )
    .await;
}

/// Fire-and-forget POST of active hosts to the orchestrator.
/// Uses HMAC signing (same pattern as wake report).
async fn report_hosts_to_master(state: &AgentState, hosts: HashSet<String>) {
    let reg = match sync::read(&state.registration).clone() {
        Some(r) => r,
        None => return,
    };

    let heartbeat_url = reg.heartbeat_url.trim_end_matches("/internal/heartbeat");
    let url = format!("{}/internal/heartbeat", heartbeat_url);

    let node_id = reg.node_id.clone();
    let secret = reg.secret.clone();
    let timestamp = chrono::Utc::now().timestamp();

    let signature = match agent_auth::sign_agent_request(&secret, &node_id, timestamp) {
        Some(s) => s,
        None => return,
    };

    let body = serde_json::json!({
        "hosts": hosts.into_iter().collect::<Vec<_>>()
    });

    let client = match reqwest::Client::builder().timeout(litebin_common::timeouts::AGENT_REPORT).build() {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "activity reporter: failed to build HTTP client");
            return;
        }
    };

    match client
        .post(&url)
        .header("X-Agent-Id", &node_id)
        .header("X-Agent-Timestamp", timestamp.to_string())
        .header("X-Agent-Signature", &signature)
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!("activity reporter: heartbeat sent to orchestrator");
        }
        Ok(resp) => {
            warn!(
                status = %resp.status(),
                "activity reporter: orchestrator returned non-success"
            );
        }
        Err(e) => {
            debug!(error = %e, "activity reporter: failed to reach orchestrator (fire-and-forget)");
        }
    }
}
