use std::time::Instant;
use tracing::{info, warn};

use crate::AppState;
use crate::nodes::client::get_node_client;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::types::{Project, ProjectStatus};

pub async fn run_reconciliation(state: AppState, node_id: Option<String>) {
    let start = Instant::now();
    info!(node_id = ?node_id, "reconciliation: starting pass");

    // Query stuck projects (deploying = incomplete deploy; stopping = incomplete stop)
    let stuck_projects = match node_id {
        Some(ref nid) => {
            sqlx::query_as::<_, Project>(
                "SELECT * FROM projects WHERE status IN ('deploying', 'stopping') AND node_id = ?",
            )
            .bind(nid)
            .fetch_all(&state.db)
            .await
        }
        None => {
            sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE status IN ('deploying', 'stopping')")
                .fetch_all(&state.db)
                .await
        }
    };

    let stuck_projects = match stuck_projects {
        Ok(p) => p,
        Err(e) => {
            warn!("reconciliation: failed to query stuck projects: {}", e);
            return;
        }
    };

    // Also check running projects on remote nodes (container may have crashed)
    let running_projects = match node_id.as_deref() {
        Some(nid) if nid != "local" => {
            match sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE status = 'running' AND node_id = ?")
                .bind(nid)
                .fetch_all(&state.db)
                .await
            {
                Ok(projects) => projects,
                Err(e) => {
                    tracing::warn!(node_id = %nid, error = %e, "reconciliation: failed to fetch running projects for node");
                    Vec::new()
                }
            }
        }
        None => {
            // On full pass, only check remote running projects (local Docker is authoritative)
            match sqlx::query_as::<_, Project>(
                "SELECT * FROM projects WHERE status = 'running' AND node_id IS NOT NULL AND node_id != 'local'",
            )
            .fetch_all(&state.db)
            .await
            {
                Ok(projects) => projects,
                Err(e) => {
                    tracing::warn!(error = %e, "reconciliation: failed to fetch remote running projects");
                    Vec::new()
                }
            }
        }
        _ => Vec::new(), // local-only pass: skip running check for local
    };

    let mut corrections = 0usize;

    for project in &stuck_projects {
        reconcile_project(&state, project, &mut corrections).await;
    }

    // Check running projects on remote nodes — if the agent says the container is gone, set to error
    for project in &running_projects {
        let Some(ref container_id) = project.container_id else { continue };
        let Some(ref nid) = project.node_id else { continue };

        let client = match get_node_client(&state.node_clients, nid) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let node = match sqlx::query_as::<_, litebin_common::types::Node>("SELECT * FROM nodes WHERE id = ?")
            .bind(nid)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
        {
            Some(n) => n,
            None => continue,
        };

        let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);

        match agent.container_status(container_id).await {
            Err(crate::nodes::client::AgentClientError::Status { code, .. })
                if code == axum::http::StatusCode::NOT_FOUND =>
            {
                set_project_error(&state, &project.id).await;
                corrections += 1;
            }
            Ok(status) if status.state != "running" => {
                set_project_error(&state, &project.id).await;
                corrections += 1;
            }
            _ => {} // agent unreachable — don't change status, heartbeat will handle offline
        }
    }

    info!(corrections, elapsed_ms = start.elapsed().as_millis(), "reconciliation: pass complete");
}

async fn reconcile_project(state: &AppState, project: &Project, corrections: &mut usize) {
    let node_id = match &project.node_id {
        Some(nid) => nid.clone(),
        None => {
            // No node assigned — set to error
            set_project_error(state, &project.id).await;
            *corrections += 1;
            return;
        }
    };

    let container_id = match &project.container_id {
        Some(cid) => cid.clone(),
        None => {
            set_project_error(state, &project.id).await;
            *corrections += 1;
            return;
        }
    };

    // Local node: check directly via DockerManager
    if node_id == "local" {
        match state.docker.is_container_running(&container_id).await {
            Ok(true) => {
                set_project_running(state, project).await;
                *corrections += 1;
            }
            _ => {
                set_project_error(state, &project.id).await;
                *corrections += 1;
            }
        }
        return;
    }

    // Remote node: call agent
    let client = match get_node_client(&state.node_clients, &node_id) {
        Ok(c) => c,
        Err(_) => {
            set_project_error(state, &project.id).await;
            *corrections += 1;
            return;
        }
    };

    // Get node host/port from DB
    let node = match sqlx::query_as::<_, litebin_common::types::Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&node_id)
        .fetch_optional(&state.db)
        .await
    {
        Ok(node) => node,
        Err(e) => {
            warn!(project_id = %project.id, error = %e, "reconciliation: node lookup failed, leaving project as is");
            return;
        }
    };

    let Some(node) = node else {
        set_project_error(state, &project.id).await;
        *corrections += 1;
        return;
    };

    let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);

    match agent.container_status(&container_id).await {
        Ok(status) => {
            if status.state == "running" {
                set_project_running(state, project).await;
            } else {
                set_project_error(state, &project.id).await;
            }
            *corrections += 1;
        }
        // Any failure (404, non-success, unreachable, bad payload) marks the
        // project errored — this pass only runs for suspected-stuck projects.
        Err(_) => {
            set_project_error(state, &project.id).await;
            *corrections += 1;
        }
    }
}

async fn set_project_error(state: &AppState, project_id: &str) {
    if let Err(e) =
        status::transition(&state.db, project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None).await
    {
        tracing::warn!(project_id, error = %e, "reconciliation: failed to set project to Error");
    }
    warn!(project_id, "reconciliation: project set to error");
}

async fn set_project_running(state: &AppState, project: &Project) {
    if let Err(e) =
        status::transition(&state.db, &project.id, ProjectStatus::Running, &ProjectUpdateFields::default(), None).await
    {
        tracing::warn!(project_id = %project.id, error = %e, "reconciliation: failed to set project to Running");
    }

    crate::routes::manage::sync_caddy(state).await;

    info!(project_id = %project.id, "reconciliation: project restored to running");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::helpers::{build_test_state, insert_idle_project, test_config};
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
    use std::sync::Arc;

    /// An agent that reports every container in `state`; `None` answers 404.
    async fn stub_agent(state: Option<&'static str>) -> i64 {
        let app = Router::new().route(
            "/containers/{id}/status",
            get(move || async move {
                match state {
                    Some(state) => Json(serde_json::json!({
                        "state": state, "mapped_port": null, "cpu_percent": 0.0, "memory_usage": 0, "memory_limit": 0
                    }))
                    .into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        i64::from(port)
    }

    /// The project's status after a pass, given what it was and the port its agent answers on.
    async fn reconciled(project_status: &str, agent_port: i64) -> String {
        let (state, db) = build_test_state(test_config()).await;
        sqlx::query(
            "INSERT INTO nodes (id, name, host, agent_port, status, created_at, updated_at)
             VALUES ('n1', 'N1', '127.0.0.1', ?, 'online', 0, 0)",
        )
        .bind(agent_port)
        .execute(&db)
        .await
        .unwrap();
        state.node_clients.insert("n1".into(), Arc::new(reqwest::Client::builder().no_proxy().build().unwrap()));
        insert_idle_project(&db, "app").await;
        sqlx::query("UPDATE projects SET status = ?, node_id = 'n1' WHERE id = 'app'")
            .bind(project_status)
            .execute(&db)
            .await
            .unwrap();

        run_reconciliation(state, Some("n1".into())).await;

        sqlx::query_scalar("SELECT status FROM projects WHERE id = 'app'").fetch_one(&db).await.unwrap()
    }

    /// Nothing listens on port 1.
    const UNREACHABLE: i64 = 1;

    #[tokio::test]
    async fn a_stuck_project_takes_the_state_its_agent_reports() {
        for stuck in ["deploying", "stopping"] {
            assert_eq!(reconciled(stuck, stub_agent(Some("running")).await).await, "running", "{stuck}");
            assert_eq!(reconciled(stuck, stub_agent(Some("exited")).await).await, "error", "{stuck}");
            assert_eq!(reconciled(stuck, stub_agent(None).await).await, "error", "{stuck}");
            assert_eq!(reconciled(stuck, UNREACHABLE).await, "error", "{stuck}");
        }
    }

    /// An unreachable agent says nothing about its containers, which may well be serving.
    #[tokio::test]
    async fn a_running_project_only_fails_when_its_agent_says_so() {
        assert_eq!(reconciled("running", UNREACHABLE).await, "running");
        assert_eq!(reconciled("running", stub_agent(Some("running")).await).await, "running");
        assert_eq!(reconciled("running", stub_agent(Some("exited")).await).await, "error");
        assert_eq!(reconciled("running", stub_agent(None).await).await, "error");
    }
}
