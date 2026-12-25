//! `l8b mcp` — stdio MCP server exposing the CLI as tools.
//!
//! Each tool runs `l8b <command> --json` as a subprocess and returns its
//! stdout as the tool result. This guarantees the protocol channel stays
//! clean (no stray progress output), inherits the CLI's auth (token/session
//! config or env), and honors `l8b.toml` defaults from the working directory.
//!
//! Transport: newline-delimited JSON-RPC 2.0 over stdio (MCP stdio).

use anyhow::Result;
use serde_json::{Value, json};

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: Value,
    /// Map tools/call arguments to `l8b` argv + optional stdin.
    invoke: fn(args: &Value) -> (Vec<String>, Option<String>),
}

/// Non-capturing closure per verb — coerces to the fn-pointer field type.
macro_rules! verb {
    ($name:expr) => {
        |a: &Value| {
            let mut argv = vec![$name.to_string(), "--json".into()];
            if let Some(v) = a["project"].as_str() {
                argv.push(v.into());
            }
            (argv, None)
        }
    };
}

fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "setup",
            description: "One-time LiteBin configuration: authenticate and bind this workspace to a server. Call with no arguments first — the result reports `state` (unconfigured | needs_binding | ambiguous | misconfigured | pairing_pending | configured) plus a `next` instruction to follow. {\"server\": url} starts device pairing (returns approval_url — have the user open it; they pick the token scope). On a server that has no admin account yet (just installed) also pass its setup code: {\"server\": url, \"setup_code\": code} — the approval_url then creates the admin account and shows the approval in one visit. {\"server\": url, \"complete\": true} finishes after approval (polls up to 60s; re-call while pairing_pending); {\"server\": url, \"action\": \"bind\"} binds an existing login. Idempotent.",
            schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "LiteBin server URL, e.g. https://l8bin.com or a self-hosted orchestrator"},
                    "setup_code": {"type": "string", "description": "Setup code from the installer's setup link — only for a server that has no admin account yet"},
                    "complete": {"type": "boolean", "description": "Finish pairing: poll for approval, store the credential, write `server` into l8b.toml"},
                    "action": {"type": "string", "enum": ["status", "bind"], "description": "status: same as no arguments; bind: bind an existing login without pairing"},
                    "scope": {"type": "string", "enum": ["read", "deploy", "manage", "admin"], "description": "Scope suggested when pairing (default manage; the approver decides)"}
                }
            }),
            invoke: |a| {
                let mut argv = vec!["__setup".into(), "--json".into()];
                // The setup code goes on stdin: argv is readable from the process list.
                let stdin = a["setup_code"].as_str().map(str::to_string);
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server-url={v}"));
                }
                if stdin.is_some() {
                    argv.push("--setup-code-stdin".into());
                }
                if a["complete"].as_bool() == Some(true) {
                    argv.push("--complete".into());
                }
                if let Some(v) = a["action"].as_str() {
                    argv.push(format!("--action={v}"));
                }
                if let Some(v) = a["scope"].as_str() {
                    argv.push(format!("--scope={v}"));
                }
                (argv, stdin)
            },
        },
        Tool {
            name: "deploy",
            description: "Build and deploy a project directory to LiteBin (auto-detects compose.yaml / docker-compose.yml, Dockerfile, or Railpack fallback). Local .env* files are included in the build automatically (no_env=true to skip). Polls until running and returns status + URL.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml). First deploy with no l8b.toml? Ask the user for a name (lowercase letters, numbers, hyphens) — never invent one"},
                    "server": {"type": "string", "description": "LiteBin server URL (default: l8b.toml server, else your only login; refused with the choices if ambiguous)"},
                    "path": {"type": "string", "description": "Project directory (default: cwd)"},
                    "port": {"type": "integer", "description": "Internal app port"},
                    "env_file": {"type": "string", "description": "Push this file as runtime env after deploying"},
                    "background": {"type": "boolean", "description": "Background project (no HTTP URL)"},
                    "no_env": {"type": "boolean", "description": "Exclude build-time env files (skip .env auto-discovery)"}
                }
            }),
            invoke: |a| {
                let mut argv = vec!["deploy".into(), "--json".into()];
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server={v}"));
                }
                if let Some(v) = a["project"].as_str() {
                    argv.push(format!("--project={v}"));
                }
                if let Some(v) = a["path"].as_str() {
                    argv.push(format!("--path={v}"));
                }
                if let Some(v) = a["port"].as_u64() {
                    argv.push(format!("--port={v}"));
                }
                if let Some(v) = a["env_file"].as_str() {
                    argv.push(format!("--env-file={v}"));
                }
                if a["background"].as_bool() == Some(true) {
                    argv.push("--background".into());
                }
                if a["no_env"].as_bool() == Some(true) {
                    argv.push("--no-env".into());
                }
                (argv, None)
            },
        },
        Tool {
            name: "status",
            description: "Project status. With wait=true, polls to a terminal state (non-zero when not running). With healthy=true, also probes the live URL for a 2xx — the definitive 'is it up?' answer.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "server": {"type": "string", "description": "LiteBin server URL (default: l8b.toml server, else your only login; refused with the choices if ambiguous)"},
                    "wait": {"type": "boolean", "description": "Wait for a terminal state"},
                    "healthy": {"type": "boolean", "description": "Probe the URL for a 2xx (implies wait)"},
                    "timeout": {"type": "integer", "description": "Wait timeout seconds (default 120)"}
                }
            }),
            invoke: |a| {
                let mut argv = vec!["status".into(), "--json".into()];
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server={v}"));
                }
                if let Some(v) = a["project"].as_str() {
                    argv.push(format!("--project={v}"));
                }
                if a["wait"].as_bool() == Some(true) || a["healthy"].as_bool() == Some(true) {
                    argv.push("--wait".into());
                }
                if a["healthy"].as_bool() == Some(true) {
                    argv.push("--healthy".into());
                }
                if let Some(v) = a["timeout"].as_u64() {
                    argv.push(format!("--timeout={v}"));
                }
                (argv, None)
            },
        },
        Tool {
            name: "list",
            description: "List all projects with live status (running first) and URLs.",
            schema: json!({"type": "object", "properties": {}}),
            invoke: |_| (vec!["list".into(), "--json".into()], None),
        },
        Tool {
            name: "logs",
            description: "Container logs for a project (or deploy logs with deploy=true).",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "server": {"type": "string", "description": "LiteBin server URL (default: l8b.toml server, else your only login; refused with the choices if ambiguous)"},
                    "tail": {"type": "integer", "description": "Number of lines (default 100)"},
                    "service": {"type": "string", "description": "Service name for multi-service projects"},
                    "deploy": {"type": "boolean", "description": "Show deploy logs instead"}
                }
            }),
            invoke: |a| {
                let project = a["project"].as_str().map(str::to_string);
                let mut argv = vec!["logs".into(), "--json".into()];
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server={v}"));
                }
                if let Some(v) = a["tail"].as_u64() {
                    argv.push(format!("--tail={v}"));
                }
                if let Some(v) = a["service"].as_str() {
                    argv.push(format!("--service={v}"));
                }
                if a["deploy"].as_bool() == Some(true) {
                    argv.push("--deploy".into());
                }
                if let Some(p) = project {
                    argv.push(p);
                }
                (argv, None)
            },
        },
        Tool {
            name: "env_list",
            description: "Runtime env keys with masked previews (values are write-only).",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "server": {"type": "string", "description": "LiteBin server URL (default: l8b.toml server, else your only login; refused with the choices if ambiguous)"}
                }
            }),
            invoke: |a| {
                let mut argv = vec!["env".into(), "list".into(), "--json".into()];
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server={v}"));
                }
                if let Some(v) = a["project"].as_str() {
                    argv.push(v.into());
                }
                (argv, None)
            },
        },
        Tool {
            name: "env_push",
            description: "Set runtime env variables (KEY→value map). merge by default; replace removes unlisted keys. apply=true recreates the container to apply immediately.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "server": {"type": "string", "description": "LiteBin server URL (default: l8b.toml server, else your only login; refused with the choices if ambiguous)"},
                    "env": {"type": "object", "description": "KEY → value pairs to set", "additionalProperties": {"type": "string"}},
                    "replace": {"type": "boolean", "description": "Remove keys not present in env"},
                    "apply": {"type": "boolean", "description": "Recreate to apply now"}
                },
                "required": ["env"]
            }),
            invoke: |a| {
                let mut argv = vec!["env".into(), "push".into(), "--stdin".into(), "--json".into()];
                if let Some(v) = a["server"].as_str() {
                    argv.push(format!("--server={v}"));
                }
                if a["replace"].as_bool() == Some(true) {
                    argv.push("--replace".into());
                }
                if a["apply"].as_bool() == Some(true) {
                    argv.push("--apply".into());
                }
                if let Some(v) = a["project"].as_str() {
                    argv.push(v.into());
                }
                let mut stdin = String::new();
                if let Some(map) = a["env"].as_object() {
                    for (k, v) in map {
                        if let Some(val) = v.as_str() {
                            stdin.push_str(&format!("{k}={val}\n"));
                        }
                    }
                }
                (argv, Some(stdin))
            },
        },
        Tool {
            name: "stop",
            description: "Stop a running project (idempotent).",
            schema: json!({
                "type": "object",
                "properties": {"project": {"type": "string", "description": "Project ID (default: l8b.toml)"}}
            }),
            invoke: verb!("stop"),
        },
        Tool {
            name: "start",
            description: "Start a stopped project; polls until running.",
            schema: json!({
                "type": "object",
                "properties": {"project": {"type": "string", "description": "Project ID (default: l8b.toml)"}}
            }),
            invoke: verb!("start"),
        },
        Tool {
            name: "restart",
            description: "Recreate the project's containers (applies pending .env changes); polls until running.",
            schema: json!({
                "type": "object",
                "properties": {"project": {"type": "string", "description": "Project ID (default: l8b.toml)"}}
            }),
            invoke: verb!("restart"),
        },
        Tool {
            name: "url",
            description: "The project's managed URL (empty for background projects).",
            schema: json!({
                "type": "object",
                "properties": {"project": {"type": "string", "description": "Project ID (default: l8b.toml)"}}
            }),
            invoke: |a| {
                let mut argv = vec!["url".into(), "--json".into()];
                if let Some(v) = a["project"].as_str() {
                    argv.push(v.into());
                }
                (argv, None)
            },
        },
        Tool {
            name: "domain_set",
            description: "Set a project's custom domain (LiteBin provisions TLS).",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "domain": {"type": "string", "description": "e.g. myapp.example.com"}
                },
                "required": ["domain"]
            }),
            invoke: |a| {
                let mut argv = vec!["domain".into(), "set".into(), "--json".into()];
                if let Some(v) = a["project"].as_str() {
                    argv.push(format!("--project={v}"));
                }
                if let Some(v) = a["domain"].as_str() {
                    argv.push(v.into());
                }
                (argv, None)
            },
        },
        Tool {
            name: "domain_remove",
            description: "Clear a project's custom domain.",
            schema: json!({
                "type": "object",
                "properties": {"project": {"type": "string", "description": "Project ID (default: l8b.toml)"}}
            }),
            invoke: |a| {
                let mut argv = vec!["domain".into(), "remove".into(), "--json".into()];
                if let Some(v) = a["project"].as_str() {
                    argv.push(format!("--project={v}"));
                }
                (argv, None)
            },
        },
        Tool {
            name: "delete",
            description: "Delete a project with its containers and volumes (admin scope). Requires confirm=true.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "Project ID (default: l8b.toml)"},
                    "confirm": {"type": "boolean", "description": "Must be true"}
                },
                "required": ["confirm"]
            }),
            invoke: |a| {
                if a["confirm"].as_bool() != Some(true) {
                    return (vec!["__rejected".into()], None);
                }
                let mut argv = vec!["delete".into(), "--yes".into(), "--json".into()];
                if let Some(v) = a["project"].as_str() {
                    argv.push(v.into());
                }
                (argv, None)
            },
        },
        Tool {
            name: "doctor",
            description: "Environment sanity checks (server reachable, auth valid, docker present, l8b.toml found) with recovery hints.",
            schema: json!({"type": "object", "properties": {}}),
            invoke: |_| (vec!["doctor".into(), "--json".into()], None),
        },
    ]
}

pub async fn run() -> Result<()> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::{mpsc, oneshot};

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            if let Ok(line) = serde_json::to_string(&msg) {
                if stdout.write_all(line.as_bytes()).await.is_err() || stdout.write_all(b"\n").await.is_err() {
                    break;
                }
                let _ = stdout.flush().await;
            }
        }
    });

    let in_flight: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(m) => m,
            Err(_) => continue, // ignore malformed lines
        };
        if msg.get("jsonrpc").is_none() {
            continue;
        }

        let Some(id) = msg.get("id").cloned() else {
            // Notifications get no response; handle cancellation for in-flight calls.
            if msg["method"].as_str() == Some("notifications/cancelled")
                && let Some(req_id) = msg.get("params").and_then(|p| p.get("requestId"))
                && let Some(cancel_tx) =
                    in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id_key(req_id))
            {
                let _ = cancel_tx.send(());
            }
            continue;
        };

        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        if method == "tools/call" {
            let key = id_key(&id);
            let (cancel_tx, cancel_rx) = oneshot::channel();
            in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), cancel_tx);

            let out_tx = out_tx.clone();
            let in_flight = Arc::clone(&in_flight);
            tokio::spawn(async move {
                let res = tools_call(&params, &out_tx, cancel_rx).await;
                in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
                if let Some(result) = res {
                    let _ = out_tx.send(jsonrpc_response(id, result));
                }
            });
        } else {
            let result = handle_sync(&method, &params);
            let _ = out_tx.send(jsonrpc_response(id, result));
        }
    }

    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

fn jsonrpc_response(id: Value, result: Result<Value, String>) -> Value {
    match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": e}}),
    }
}

fn progress_notification(token: &Value, progress: u64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": progress,
            "message": message,
        }
    })
}

fn handle_sync(method: &str, params: &Value) -> Result<Value, String> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "litebin", "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": tools().iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.schema,
            })).collect::<Vec<_>>()
        })),
        _ => Err(format!("method not found: {method}")),
    }
}

/// Returns `None` when the call was cancelled via `notifications/cancelled`.
async fn tools_call(
    params: &Value,
    out_tx: &tokio::sync::mpsc::UnboundedSender<Value>,
    mut cancel_rx: tokio::sync::oneshot::Receiver<()>,
) -> Option<Result<Value, String>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let name = params["name"].as_str().unwrap_or_default().to_string();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let progress_token = params.get("_meta").and_then(|m| m.get("progressToken")).filter(|v| !v.is_null()).cloned();

    let all = tools();
    let Some(tool) = all.iter().find(|t| t.name == name) else {
        return Some(Err(format!("unknown tool: {name}")));
    };

    let (argv, stdin_data) = (tool.invoke)(&args);
    if argv.first().map(String::as_str) == Some("__rejected") {
        return Some(Ok(json!({
            "content": [{"type": "text", "text": "Refused: confirm must be true to delete a project."}],
            "isError": true
        })));
    }

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Some(Err(format!("failed to resolve l8b binary: {e}"))),
    };

    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(&argv)
        .env("L8B_MCP", "1") // subprocess knows it serves an agent → agent-shaped recovery hints
        .stdin(if stdin_data.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // inherit the auth environment as-is (L8B_SERVER/L8B_TOKEN or stored config)

    let mut spawned = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Some(Err(format!("failed to spawn l8b: {e}"))),
    };

    if let Some(data) = stdin_data
        && let Some(mut si) = spawned.stdin.take()
    {
        if let Err(e) = si.write_all(data.as_bytes()).await {
            return Some(Err(format!("failed to feed stdin: {e}")));
        }
        let _ = si.shutdown().await;
    }

    let mut child_stdout = spawned.stdout.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut out) = child_stdout {
            let _ = out.read_to_end(&mut buf).await;
        }
        buf
    });

    let progress_step = Arc::new(AtomicU64::new(0));
    let mut child_stderr = spawned.stderr.take();
    let stderr_tx = out_tx.clone();
    let stderr_token = progress_token.clone();
    let stderr_step = Arc::clone(&progress_step);
    let stderr_task = tokio::spawn(async move {
        let mut full = String::new();
        let Some(ref mut err) = child_stderr else {
            return full;
        };
        let mut chunk = [0u8; 4096];
        let mut pending = String::new();
        let mut last_emit = Instant::now() - Duration::from_secs(1);

        loop {
            match err.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let s = String::from_utf8_lossy(&chunk[..n]);
                    full.push_str(&s);
                    pending.push_str(&s);
                    while let Some(pos) = pending.find(['\n', '\r']) {
                        let line = pending[..pos].trim().to_string();
                        pending.drain(..=pos);
                        if !line.is_empty()
                            && let Some(ref tok) = stderr_token
                            && last_emit.elapsed() >= Duration::from_millis(250)
                        {
                            let step = stderr_step.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = stderr_tx.send(progress_notification(tok, step, &line));
                            last_emit = Instant::now();
                        }
                    }
                }
            }
        }
        full
    });

    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    heartbeat.tick().await; // skip immediate tick

    let status = loop {
        tokio::select! {
            _ = &mut cancel_rx => {
                let _ = spawned.kill().await;
                let _ = spawned.wait().await;
                stdout_task.abort();
                stderr_task.abort();
                return None;
            }
            _ = heartbeat.tick(), if progress_token.is_some() => {
                if let Some(ref tok) = progress_token {
                    let step = progress_step.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = out_tx.send(progress_notification(tok, step, &format!("{name} in progress...")));
                }
            }
            res = spawned.wait() => {
                break res;
            }
        }
    };

    let status = match status {
        Ok(s) => s,
        Err(e) => return Some(Err(format!("tool failed: {e}"))),
    };

    let stdout_bytes = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default().trim().to_string();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let ok = status.success();
    let text = if ok { stdout } else { format!("{stdout}\n{stderr}").trim().to_string() };

    Some(Ok(json!({
        "content": [{"type": "text", "text": text}],
        "isError": !ok
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schemas_are_valid_json_objects() {
        for t in tools() {
            assert_eq!(t.schema["type"], "object", "{}", t.name);
        }
    }

    #[test]
    fn env_push_maps_object_to_stdin() {
        let all = tools();
        let tool = all.iter().find(|t| t.name == "env_push").unwrap();
        let (_, stdin) = (tool.invoke)(&json!({"env": {"A": "1", "B": "two"}, "apply": true}));
        let stdin = stdin.unwrap();
        assert!(stdin.contains("A=1\n") && stdin.contains("B=two\n"));
    }

    #[test]
    fn delete_requires_confirm() {
        let all = tools();
        let tool = all.iter().find(|t| t.name == "delete").unwrap();
        let (argv, _) = (tool.invoke)(&json!({"confirm": false}));
        assert_eq!(argv[0], "__rejected");
    }

    #[test]
    fn setup_maps_args_to_argv() {
        let all = tools();
        let tool = all.iter().find(|t| t.name == "setup").unwrap();

        let (argv, _) = (tool.invoke)(&json!({}));
        assert_eq!(argv, vec!["__setup", "--json"]);

        let (argv, _) =
            (tool.invoke)(&json!({"server": "https://a.io", "complete": true, "action": "bind", "scope": "read"}));
        assert_eq!(
            argv,
            vec!["__setup", "--json", "--server-url=https://a.io", "--complete", "--action=bind", "--scope=read"]
        );

        let secret = "9f3c-secret-value";
        let (argv, stdin) = (tool.invoke)(&json!({"server": "https://a.io", "setup_code": secret}));
        assert_eq!(argv, vec!["__setup", "--json", "--server-url=https://a.io", "--setup-code-stdin"]);
        assert_eq!(stdin.as_deref(), Some(secret));
        assert!(!argv.iter().any(|arg| arg.contains(secret)), "the setup code leaked into argv: {argv:?}");

        // Unknown inputs such as "token" are ignored.
        let (_, stdin) = (tool.invoke)(&json!({"server": "https://a.io"}));
        assert_eq!(stdin, None);
        let (argv, stdin) = (tool.invoke)(&json!({"server": "https://a.io", "token": secret}));
        assert_eq!(argv, vec!["__setup", "--json", "--server-url=https://a.io"]);
        assert_eq!(stdin, None);

        // setup is advertised first — agents skim tools/list top-down
        assert_eq!(all.first().unwrap().name, "setup");
    }

    #[test]
    fn progress_notification_matches_mcp_shape() {
        let tok = json!("tok-42");
        let n = progress_notification(&tok, 3, "building image");
        assert_eq!(n["jsonrpc"], "2.0");
        assert_eq!(n["method"], "notifications/progress");
        assert_eq!(n["params"]["progressToken"], "tok-42");
        assert_eq!(n["params"]["progress"], 3);
        assert_eq!(n["params"]["message"], "building image");
    }

    #[test]
    fn id_key_distinguishes_types_and_matches_roundtrip() {
        assert_eq!(id_key(&json!(1)), id_key(&json!(1)));
        assert_eq!(id_key(&json!("abc")), id_key(&json!("abc")));
        assert_ne!(id_key(&json!(1)), id_key(&json!("1")));
    }

    #[test]
    fn handle_sync_serves_initialize_ping_and_tools_list() {
        let init = handle_sync("initialize", &json!({"protocolVersion": "2025-06-18"})).unwrap();
        assert_eq!(init["serverInfo"]["name"], "litebin");
        assert_eq!(handle_sync("ping", &json!({})).unwrap(), json!({}));
        let list = handle_sync("tools/list", &json!({})).unwrap();
        assert_eq!(list["tools"].as_array().unwrap().len(), tools().len());
        assert!(handle_sync("nope", &json!({})).is_err());
    }
}
