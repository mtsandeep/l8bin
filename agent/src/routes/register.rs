use axum::{Json, extract::State, http::StatusCode};
use litebin_common::agent_api::RegisterRequest;

use crate::config::AgentRegistration;
use litebin_common::sync;

/// POST /internal/register — called by orchestrator over mTLS to push config.
pub async fn register(State(state): State<crate::AgentState>, Json(req): Json<RegisterRequest>) -> StatusCode {
    let reg = AgentRegistration {
        node_id: req.node_id,
        secret: req.secret,
        domain: req.domain,
        wake_report_url: req.wake_report_url,
        heartbeat_url: req.heartbeat_url,
    };

    tracing::info!(
        node_id = %reg.node_id,
        domain = %reg.domain,
        "received registration from orchestrator"
    );

    // Persist to file for restarts
    if let Err(e) = crate::save_registration_to_file(&reg) {
        tracing::error!(error = %e, "failed to persist registration");
        return StatusCode::INTERNAL_SERVER_ERROR;
    }

    // Update in-memory state
    {
        let mut guard = sync::write(&state.registration);
        *guard = Some(reg);
    }

    StatusCode::OK
}
