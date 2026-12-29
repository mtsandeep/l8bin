use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{info, warn};

use dashmap::DashMap;
use std::time::Instant;

use crate::AppState;
use crate::nodes::client::get_node_client;
use litebin_common::types::{HealthReport, NodeStatus};

pub async fn run_heartbeat(state: AppState, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let interval = Duration::from_secs(state.config.heartbeat_interval_secs);
    // Backoff schedule per failing node — probing a dead node every interval
    // forever is pointless; the dashboard Connect button always bypasses it.
    let next_check: Arc<DashMap<String, Instant>> = Arc::new(DashMap::new());

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                tracing::info!("heartbeat shutting down");
                break;
            }
            _ = sleep(interval) => {
                run_heartbeat_pass(&state, &next_check).await;
            }
        }
    }
}

async fn run_heartbeat_pass(state: &AppState, next_check: &Arc<DashMap<String, Instant>>) {
    // Refresh local node stats via sysinfo (no agent needed)
    refresh_local_node(state).await;

    // Query all non-decommissioned remote nodes
    let nodes = sqlx::query_as::<_, litebin_common::types::Node>(
        "SELECT * FROM nodes WHERE status != 'decommissioned' AND id != 'local'",
    )
    .fetch_all(&state.db)
    .await;

    let nodes = match nodes {
        Ok(n) => n,
        Err(e) => {
            warn!("heartbeat: failed to query nodes: {}", e);
            return;
        }
    };

    let now = Instant::now();
    let handles: Vec<_> = nodes
        .into_iter()
        .filter(|node| next_check.get(&node.id).map(|t| now >= *t).unwrap_or(true))
        .map(|node| {
            let state = state.clone();
            let next_check = next_check.clone();
            tokio::spawn(async move { poll_node(&state, &node, &next_check).await })
        })
        .collect();

    for handle in handles {
        let _ = handle.await;
    }
}

async fn refresh_local_node(state: &AppState) {
    // Only refresh what we read — new_all()/refresh_all() would rebuild the
    // process, disk, network and component tables on every heartbeat tick.
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let total = sys.total_memory() as i64;
    let available = sys.available_memory() as i64;
    let cpu = std::thread::available_parallelism().map(|n| n.get() as f64).unwrap_or(1.0);
    let (df, dt) = litebin_common::sys::disk_space();
    let disk_free = df as i64;
    let disk_total = dt as i64;
    let container_count = state.docker.running_container_count().await.unwrap_or(0) as i64;
    let now = chrono::Utc::now().timestamp();

    if let Err(e) = sqlx::query(
        "UPDATE nodes SET total_memory = ?, total_cpu = ?, available_memory = ?, disk_free = ?, disk_total = ?, container_count = ?, last_seen_at = ?, updated_at = ? WHERE id = 'local'",
    )
    .bind(total)
    .bind(cpu)
    .bind(available)
    .bind(disk_free)
    .bind(disk_total)
    .bind(container_count)
    .bind(now)
    .bind(now)
    .execute(&state.db)
    .await
    {
        tracing::warn!(error = %e, "heartbeat: failed to update local node stats");
    }
}

async fn poll_node(state: &AppState, node: &litebin_common::types::Node, next_check: &Arc<DashMap<String, Instant>>) {
    // For pending_setup nodes, attempt to connect (push config)
    if node.status == NodeStatus::PendingSetup {
        attempt_connect(state, node).await;
        return;
    }

    let client = match get_node_client(&state.node_clients, &node.id) {
        Ok(c) => c,
        Err(_) => {
            // Pool misses are stale, not fatal: it's built once at boot from
            // online nodes, so a node that was offline at boot (or flapped)
            // would otherwise fail every poll forever without ever dialing.
            match crate::nodes::client::build_node_client(
                &state.config.ca_cert_path,
                &state.config.client_cert_path,
                &state.config.client_key_path,
            ) {
                Ok(c) => {
                    let c = Arc::new(c);
                    state.node_clients.insert(node.id.clone(), c.clone());
                    c
                }
                Err(_) => {
                    handle_failure(state, node).await;
                    return;
                }
            }
        }
    };

    let agent = crate::nodes::client::AgentClient::new(client, node, &state.config);

    match agent.health().await {
        Ok(health) => {
            next_check.remove(&node.id);
            handle_success(state, node, &health).await;
            if health.registered == Some(false) {
                let register_request = litebin_common::agent_api::RegisterRequest {
                    node_id: node.id.clone(),
                    secret: node.agent_secret.clone().unwrap_or_default(),
                    domain: state.platform.domain().to_string(),
                    wake_report_url: crate::routes::nodes::format_wake_report_url(state),
                    heartbeat_url: crate::routes::nodes::format_heartbeat_url(state),
                };
                match agent.register(&register_request).await {
                    Ok(()) => info!(node_id = %node.id, "heartbeat: re-registered unregistered agent"),
                    Err(e) => warn!(node_id = %node.id, error = %e, "heartbeat: failed to re-register agent"),
                }
            }
        }
        Err(_) => {
            schedule_backoff(state, node, next_check);
            handle_failure(state, node).await;
        }
    }
}

// Failing nodes back off exponentially: the first 5 fails poll every
// interval, then interval x 2^n capped at 15 minutes.
fn schedule_backoff(state: &AppState, node: &litebin_common::types::Node, next_check: &Arc<DashMap<String, Instant>>) {
    if node.fail_count < 5 {
        return;
    }
    let base = state.config.heartbeat_interval_secs;
    let shift = u32::try_from((node.fail_count - 5).min(5)).unwrap_or(5);
    let secs = (base << shift).min(900);
    next_check.insert(node.id.clone(), Instant::now() + Duration::from_secs(secs));
}

async fn handle_success(state: &AppState, node: &litebin_common::types::Node, health: &HealthReport) {
    let now = chrono::Utc::now().timestamp();
    // Only update public_ip from agent if not already set (e.g. manually via dashboard)
    let public_ip = match (&node.public_ip, &health.public_ip) {
        (Some(ip), _) if !ip.is_empty() => Some(ip.clone()),
        (_, agent_ip) => agent_ip.clone(),
    };
    if let Err(e) = sqlx::query(
        "UPDATE nodes SET last_seen_at = ?, fail_count = 0, status = 'online',
         total_memory = ?, total_cpu = ?, available_memory = ?, disk_free = ?, disk_total = ?, container_count = ?,
         public_ip = ?, architecture = ?, version = ?, protocol_version = ?, backup_capable = ?, updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(health.memory_total as i64)
    .bind(health.cpu_cores as f64)
    .bind(health.memory_available as i64)
    .bind(health.disk_free as i64)
    .bind(health.disk_total as i64)
    .bind(health.container_count as i64)
    .bind(&public_ip)
    .bind(&health.architecture)
    .bind(&health.version)
    .bind(health.protocol_version as i64)
    .bind(health.backup_capable as i64)
    .bind(now)
    .bind(&node.id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(node_id = %node.id, error = %e, "heartbeat: failed to update node on success");
    }

    info!(node_id = %node.id, "heartbeat: node online");
}

async fn handle_failure(state: &AppState, node: &litebin_common::types::Node) {
    let now = chrono::Utc::now().timestamp();

    // Increment fail_count
    if let Err(e) = sqlx::query("UPDATE nodes SET fail_count = fail_count + 1, updated_at = ? WHERE id = ?")
        .bind(now)
        .bind(&node.id)
        .execute(&state.db)
        .await
    {
        tracing::warn!(node_id = %node.id, error = %e, "heartbeat: failed to increment fail_count");
    }

    // Re-read fail_count
    let new_count: i64 =
        match sqlx::query_scalar("SELECT fail_count FROM nodes WHERE id = ?").bind(&node.id).fetch_one(&state.db).await
        {
            Ok(count) => count,
            Err(e) => {
                tracing::error!(node_id = %node.id, error = %e, "heartbeat: failed to read fail_count, treating as 0");
                0
            }
        };

    warn!(node_id = %node.id, fail_count = new_count, "heartbeat: node poll failed");

    if new_count >= 3 {
        if let Err(e) = sqlx::query("UPDATE nodes SET status = 'offline', updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(&node.id)
            .execute(&state.db)
            .await
        {
            tracing::error!(node_id = %node.id, error = %e, "heartbeat: failed to mark node offline");
        }

        warn!(node_id = %node.id, "heartbeat: node marked offline, triggering reconciliation");

        // Trigger reconciliation for this node's projects
        crate::nodes::reconciliation::run_reconciliation(state.clone(), Some(node.id.clone())).await;
    }
}

/// Attempt to connect a pending_setup node: health check + push config via mTLS.
async fn attempt_connect(state: &AppState, node: &litebin_common::types::Node) {
    info!(node_id = %node.id, "heartbeat: attempting to connect pending_setup node");

    let client = match get_node_client(&state.node_clients, &node.id) {
        Ok(c) => c,
        Err(_) => {
            match crate::nodes::client::build_node_client(
                &state.config.ca_cert_path,
                &state.config.client_cert_path,
                &state.config.client_key_path,
            ) {
                Ok(c) => {
                    let client = Arc::new(c);
                    state.node_clients.insert(node.id.clone(), client.clone());
                    client
                }
                Err(e) => {
                    warn!(node_id = %node.id, error = %e, "heartbeat: cannot build mTLS client");
                    return;
                }
            }
        }
    };

    let agent = crate::nodes::client::AgentClient::new(client, node, &state.config);

    // Health check
    let health = match agent.health().await {
        Ok(h) => h,
        Err(e) => {
            warn!(node_id = %node.id, error = %e, "heartbeat: agent health check failed");
            return;
        }
    };

    // Push config via POST /internal/register
    let secret = node.agent_secret.clone().unwrap_or_default();
    let register_request = litebin_common::agent_api::RegisterRequest {
        node_id: node.id.clone(),
        secret,
        domain: state.platform.domain(),
        wake_report_url: crate::routes::nodes::format_wake_report_url(state),
        heartbeat_url: crate::routes::nodes::format_heartbeat_url(state),
    };

    if let Err(e) = agent.register(&register_request).await {
        warn!(node_id = %node.id, error = %e, "heartbeat: failed to push config");
        return;
    }
    info!(node_id = %node.id, "heartbeat: config pushed to agent");

    // Update node status to online
    let now = chrono::Utc::now().timestamp();
    // Only update public_ip from agent if not already set (e.g. manually via dashboard)
    let public_ip = match (&node.public_ip, &health.public_ip) {
        (Some(ip), _) if !ip.is_empty() => Some(ip.clone()),
        (_, agent_ip) => agent_ip.clone(),
    };
    if let Err(e) = sqlx::query(
        "UPDATE nodes SET status = 'online', fail_count = 0, total_memory = ?, total_cpu = ?, available_memory = ?, disk_free = ?, disk_total = ?, container_count = ?, public_ip = ?, architecture = ?, version = ?, protocol_version = ?, backup_capable = ?, last_seen_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(health.memory_total as i64)
    .bind(health.cpu_cores as f64)
    .bind(health.memory_available as i64)
    .bind(health.disk_free as i64)
    .bind(health.disk_total as i64)
    .bind(health.container_count as i64)
    .bind(&public_ip)
    .bind(&health.architecture)
    .bind(&health.version)
    .bind(health.protocol_version as i64)
    .bind(health.backup_capable as i64)
    .bind(now)
    .bind(now)
    .bind(&node.id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(node_id = %node.id, error = %e, "heartbeat: failed to update node on connect");
    }

    info!(node_id = %node.id, "heartbeat: node connected and online");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::helpers::{build_test_state, test_config};
    use litebin_common::types::{ImageStats, Node};

    async fn insert_node(db: &sqlx::SqlitePool, status: &str, fail_count: i64) {
        sqlx::query(
            "INSERT INTO nodes (id, name, host, agent_port, status, fail_count, created_at, updated_at)
             VALUES ('n1', 'N1', '127.0.0.1', 1, ?, ?, 0, 0)",
        )
        .bind(status)
        .bind(fail_count)
        .execute(db)
        .await
        .unwrap();
    }

    async fn node(db: &sqlx::SqlitePool) -> Node {
        sqlx::query_as("SELECT * FROM nodes WHERE id = 'n1'").fetch_one(db).await.unwrap()
    }

    fn healthy() -> HealthReport {
        HealthReport {
            version: "9.9.9".into(),
            protocol_version: 1,
            backup_capable: true,
            registered: Some(true),
            architecture: "x86_64".into(),
            docker_rootless: None,
            memory_available: 1,
            memory_total: 2,
            cpu_cores: 4,
            disk_free: 3,
            disk_total: 4,
            container_count: 5,
            image_stats: ImageStats::default(),
            public_ip: Some("203.0.113.9".into()),
        }
    }

    #[tokio::test]
    async fn an_answering_node_comes_back_online_with_its_stats() {
        let (state, db) = build_test_state(test_config()).await;
        insert_node(&db, "offline", 7).await;

        handle_success(&state, &node(&db).await, &healthy()).await;

        let after = node(&db).await;
        assert_eq!(after.status, NodeStatus::Online);
        assert_eq!(after.fail_count, 0);
        assert_eq!(after.version.as_deref(), Some("9.9.9"));
        assert_eq!(after.public_ip.as_deref(), Some("203.0.113.9"));
        assert!(after.last_seen_at.is_some());
    }

    /// The dashboard's IP wins over the one the agent detects.
    #[tokio::test]
    async fn a_public_ip_set_by_hand_is_kept() {
        let (state, db) = build_test_state(test_config()).await;
        insert_node(&db, "online", 0).await;
        sqlx::query("UPDATE nodes SET public_ip = '198.51.100.1' WHERE id = 'n1'").execute(&db).await.unwrap();

        handle_success(&state, &node(&db).await, &healthy()).await;

        assert_eq!(node(&db).await.public_ip.as_deref(), Some("198.51.100.1"));
    }

    #[tokio::test]
    async fn a_node_goes_offline_on_the_third_miss() {
        let (state, db) = build_test_state(test_config()).await;
        insert_node(&db, "online", 0).await;

        for (misses, expected) in [(1, NodeStatus::Online), (2, NodeStatus::Online), (3, NodeStatus::Offline)] {
            handle_failure(&state, &node(&db).await).await;
            let after = node(&db).await;
            assert_eq!((after.fail_count, after.status), (misses, expected));
        }
    }

    #[tokio::test]
    async fn backoff_starts_at_five_misses_and_is_capped() {
        let (state, db) = build_test_state(test_config()).await;
        insert_node(&db, "offline", 0).await;
        let mut node = node(&db).await;
        let next_check = Arc::new(DashMap::new());

        node.fail_count = 4;
        schedule_backoff(&state, &node, &next_check);
        assert!(next_check.is_empty(), "the first misses are polled at the normal interval");

        node.fail_count = 5;
        schedule_backoff(&state, &node, &next_check);
        let first = *next_check.get("n1").unwrap();
        node.fail_count = 1000;
        schedule_backoff(&state, &node, &next_check);
        let last = *next_check.get("n1").unwrap();
        assert!(first < last);
        assert!(last <= Instant::now() + Duration::from_secs(900));
    }
}
