//! The import preview resolves the compose an import would store and runs the
//! standard compatibility pipeline on it — findings and capability
//! requirements must match what the import actually creates.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::helpers::logged_in_server_with;

#[tokio::test]
async fn host_network_single_container_previews_as_capability_requirement() {
    let server = logged_in_server_with("previewuser").await;

    let payload = json!({
        "node_id": "local",
        "project_id": "demo-restart",
        "deploy_type": "image",
        "compose_working_dir": null,
        "compose_file_found": false,
        "public_service": null,
        "containers": [{
            "container_id": "cid-host-1",
            "original_name": "demo-restart",
            "service_name": "web",
            "image": "alpine:3",
            "state": "running",
            "ports": [{ "internal": 8080, "external": null, "protocol": "tcp" }],
            "volumes": [],
            "suggested_public": true,
            "image_is_local": false,
            "cmd": [],
            "entrypoint": [],
            "restart": "always",
            "network_mode": "host",
            "labels": { "foo": "bar" },
            "recreate_reasons": []
        }]
    });

    let resp = server.post("/scan/preview").json(&payload).await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();

    // Host networking is a capability requirement (granted on the review
    // screen), not a blocking finding.
    let caps = body["required_capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|c| c == "host-network"), "capabilities: {caps:?}");
    let findings = body["findings"].as_array().unwrap();
    assert!(findings.iter().all(|f| f["disposition"] != "unsupported"), "findings: {findings:?}");

    // The resolved compose carries the container's runtime shape.
    let yaml = body["resolved_compose"].as_str().unwrap();
    assert!(yaml.contains("network_mode: host"), "yaml:\n{yaml}");
    assert!(yaml.contains("restart: \"always\""), "yaml:\n{yaml}");
    assert!(yaml.contains("\"foo\": \"bar\""), "yaml:\n{yaml}");
    // Ports are omitted for host services — docker ignores `-p` under host
    // networking and the create path rejects them.
    assert!(!yaml.contains("ports:"), "yaml:\n{yaml}");
}
