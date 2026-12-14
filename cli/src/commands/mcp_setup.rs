//! `l8b __setup` — the state machine behind the `setup` MCP tool. Agents
//! drive it: status (no args) → pair (`--server-url`) → complete (`--complete`)
//! → bind (`--action=bind`). The MCP always invokes it with `--json`, so every
//! response is one machine-readable object with a `next` instruction.

use anyhow::{Result, bail};
use clap::ValueEnum;
use serde_json::json;
use std::path::Path;

use crate::auth::{self, PairingPoll};
use crate::config::{CredentialStore, PairingSession, ServerCredential, normalize_server, unix_now};
use crate::out::Out;

/// Cap on one `complete` call's polling — under the server's device-token
/// rate limit and typical MCP tool timeouts.
const COMPLETE_POLL_SECS: i64 = 60;

pub(crate) struct SetupToolArgs {
    pub server: Option<String>,
    pub complete: bool,
    pub action: Option<SetupAction>,
    pub scope: Option<String>,
    pub setup_code: Option<String>,
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SetupAction {
    Status,
    Bind,
}

pub(crate) async fn run(args: SetupToolArgs, out: &Out) -> Result<()> {
    let server = args.server.as_deref().map(normalize_server);
    match (server, args.action.unwrap_or(SetupAction::Status)) {
        (Some(s), SetupAction::Bind) => bind(&s, out).await,
        (None, SetupAction::Bind) => {
            let logins =
                CredentialStore::load().logged_in_servers().iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
            bail!(crate::out::fail(
                "bind needs a server",
                format!(
                    "pass one of the stored logins{hint}",
                    hint = if logins.is_empty() { String::new() } else { format!(": {logins}") }
                ),
            ));
        }
        (server, SetupAction::Status) if args.complete => {
            let server = server.or_else(|| PairingSession::load().map(|p| p.server));
            match server {
                Some(s) => complete(&s, out).await,
                None => bail!(crate::out::fail(
                    "no pairing in progress",
                    "start one: call setup with {\"server\": \"<url>\"}"
                )),
            }
        }
        (None, SetupAction::Status) => status(out),
        (Some(s), SetupAction::Status) => {
            // Smart path: pair only when needed.
            if CredentialStore::load().get(&s).is_some() {
                bind(&s, out).await
            } else {
                start(&s, args.scope.as_deref(), args.setup_code.as_deref(), out).await
            }
        }
    }
}

/// Pure snapshot of where this machine/workspace stands.
#[derive(Debug, PartialEq)]
enum SetupState {
    /// l8b.toml names a server that has a stored login.
    Configured { server: String },
    /// l8b.toml names a server with no stored login.
    Misconfigured { server: String },
    /// An unexpired pairing session exists.
    PairingPending { server: String },
    /// No l8b.toml server; exactly one login.
    NeedsBinding { server: String },
    /// No l8b.toml server; multiple logins.
    Ambiguous { choices: Vec<String> },
    /// No logins, no binding, no pairing.
    Unconfigured,
}

fn compute_state(toml_server: Option<&str>, logins: &[String], pairing: Option<&PairingSession>) -> SetupState {
    if let Some(s) = toml_server {
        let s = normalize_server(s);
        return if logins.contains(&s) {
            SetupState::Configured { server: s }
        } else {
            SetupState::Misconfigured { server: s }
        };
    }
    if let Some(p) = pairing.filter(|p| !p.expired()) {
        return SetupState::PairingPending { server: p.server.clone() };
    }
    match logins.len() {
        0 => SetupState::Unconfigured,
        1 => SetupState::NeedsBinding { server: logins[0].clone() },
        _ => SetupState::Ambiguous { choices: logins.to_vec() },
    }
}

fn state_name(state: &SetupState) -> &'static str {
    match state {
        SetupState::Configured { .. } => "configured",
        SetupState::Misconfigured { .. } => "misconfigured",
        SetupState::PairingPending { .. } => "pairing_pending",
        SetupState::NeedsBinding { .. } => "needs_binding",
        SetupState::Ambiguous { .. } => "ambiguous",
        SetupState::Unconfigured => "unconfigured",
    }
}

/// The exact follow-up for the driving agent, embedded with the tool call to make.
fn next_instruction(state: &SetupState) -> String {
    match state {
        SetupState::Configured { .. } =>
            "Nothing to do — auth is stored and this workspace is bound. Verify live access with the `doctor` tool, then `deploy`.".into(),
        SetupState::Misconfigured { server } => {
            format!("This workspace's l8b.toml names {server} but there is no stored login for it. If that is still the right server, call setup with {} to pair; otherwise bind a different one with {{\"server\": \"<url>\", \"action\": \"bind\"}}.", pair_call(server))
        }
        SetupState::PairingPending { server } =>
            format!("A pairing is waiting for approval. Have the user open the approval_url from the earlier response in their browser, then call setup with {{\"server\": \"{server}\", \"complete\": true}}."),
        SetupState::NeedsBinding { server } =>
            format!("One stored login ({server}) is not yet bound to this workspace. If that is the intended server, call setup with {{\"server\": \"{server}\", \"action\": \"bind\"}}; otherwise ask the user which server this project deploys to."),
        SetupState::Ambiguous { choices } =>
            format!("Multiple stored logins and this workspace is not bound to one. Ask the user which server this project deploys to, then call setup with {{\"server\": \"<url>\", \"action\": \"bind\"}}. Choices: {}", choices.join(", ")),
        SetupState::Unconfigured =>
            "No LiteBin auth on this machine. Ask the user for their LiteBin server URL — the dashboard address (or self-host one: https://l8bin.com). Call setup with {\"server\": \"<url>\"} to pair; on a server that has no admin account yet add its setup code: {\"server\": \"<url>\", \"setup_code\": \"<code>\"}. No server yet? See \"Installing a LiteBin server\" in https://l8bin.com/llms.txt.".into(),
    }
}

fn pair_call(server: &str) -> String {
    format!("{{\"server\": \"{server}\"}}")
}

/// Setup code for the approval link; `None` once the server has an admin, an error while it has none.
fn setup_code_to_attach(needs_setup: bool, setup_code: Option<&str>, server: &str) -> Result<Option<String>> {
    let code = setup_code.map(str::trim).filter(|c| !c.is_empty());
    match (needs_setup, code) {
        (false, _) => Ok(None),
        (true, Some(code)) => Ok(Some(code.to_string())),
        (true, None) => Err(crate::out::fail(
            format!("{server} has no admin account yet"),
            "call setup with {\"server\": \"<url>\", \"setup_code\": \"<code>\"} — the code is in the setup link the installer printed. The returned approval_url creates the admin account and then shows the approval",
        )),
    }
}

/// What the agent tells the user about the approval link.
fn pairing_next(session: &PairingSession) -> String {
    if session.setup_code.is_some() {
        format!(
            "Have the user open approval_url in a browser. This server has no admin account yet, so the link first has them create it (they choose the username and password) and then shows the approval for this client; they approve and pick the token scope. Then call setup with {{\"server\": \"{}\", \"complete\": true}}.",
            session.server
        )
    } else {
        format!(
            "Have the user open approval_url in a browser where they are logged into the LiteBin dashboard; they approve and pick the token scope. Then call setup with {{\"server\": \"{}\", \"complete\": true}}.",
            session.server
        )
    }
}

fn status(out: &Out) -> Result<()> {
    let store = CredentialStore::load();
    let logins: Vec<String> = store.logged_in_servers().iter().map(|s| s.to_string()).collect();
    let pairing = PairingSession::load();
    let toml_server = crate::project_config::load(Path::new(".")).and_then(|c| c.server);
    let state = compute_state(toml_server.as_deref(), &logins, pairing.as_ref());

    let mut payload = json!({
        "state": state_name(&state),
        "logins": logins,
        "workspace_dir": std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default(),
        "next": next_instruction(&state),
    });
    match &state {
        SetupState::Configured { server } | SetupState::Misconfigured { server } => {
            payload["server"] = json!(server);
        }
        SetupState::PairingPending { .. } => {
            if let Some(p) = pairing.as_ref() {
                payload["pairing"] = json!({
                    "server": p.server,
                    "user_code": p.user_code,
                    "approval_url": p.approval_url(),
                    "expires_at": p.expires_at,
                });
            }
        }
        _ => {}
    }
    emit(out, &payload)
}

/// Start device pairing for `server` and persist the session.
async fn start(server: &str, scope: Option<&str>, setup_code: Option<&str>, out: &Out) -> Result<()> {
    // Fail fast on an unreachable URL instead of a pairing that can never be approved.
    let probe = crate::http::builder().timeout(std::time::Duration::from_secs(10)).build()?;
    match probe.get(format!("{}/health", server.trim_end_matches('/'))).send().await {
        Ok(r) if r.status().is_success() => {}
        Ok(r) => bail!(crate::out::fail(
            format!("server unhealthy at {server} (HTTP {})", r.status()),
            "verify the URL — is LiteBin running there? Self-host one: https://l8bin.com",
        )),
        Err(e) => bail!(crate::out::fail(
            format!("server unreachable at {server}: {e}"),
            "verify the URL — is LiteBin running there? Self-host one: https://l8bin.com",
        )),
    }
    let setup_code = setup_code_to_attach(server_needs_setup(server).await, setup_code, server)?;

    let client_name = std::env::var("L8B_CLIENT_NAME").unwrap_or_else(|_| "l8b MCP".to_string());
    let start = auth::start_pairing(server, scope.unwrap_or("manage"), &client_name).await?;
    let session = PairingSession {
        server: start.server.clone(),
        device_code: start.device_code,
        user_code: start.user_code,
        interval: start.interval,
        expires_at: start.expires_at,
        setup_code,
    };
    session.save()?; // last start wins — concurrent setups clobber, fine for one machine

    emit(
        out,
        &json!({
            "state": "pairing_pending",
            "server": session.server,
            "approval_url": session.approval_url(),
            "user_code": session.user_code,
            "expires_in": (session.expires_at - unix_now()).max(0),
            "interval": session.interval,
            "next": pairing_next(&session),
        }),
    )
}

/// Whether `server` still needs its first admin account. Any doubt counts as
/// "no": an older server without the endpoint pairs the plain way.
async fn server_needs_setup(server: &str) -> bool {
    let Ok(client) = crate::http::builder().timeout(std::time::Duration::from_secs(10)).build() else {
        return false;
    };
    let url = format!("{}/auth/setup", server.trim_end_matches('/'));
    match client.get(&url).send().await {
        Ok(resp) => resp.json::<serde_json::Value>().await.map(|s| s["needs_setup"] == true).unwrap_or(false),
        Err(_) => false,
    }
}

/// Poll the pending pairing; on approval store the credential and bind the workspace.
async fn complete(server: &str, out: &Out) -> Result<()> {
    if CredentialStore::load().get(server).is_some() {
        return bind(server, out).await; // a later CLI login already satisfied this server
    }
    let Some(session) = PairingSession::load() else {
        bail!(crate::out::fail(
            format!("no pairing in progress for {server}"),
            format!("start one: call setup with {{\"server\": \"{server}\"}}"),
        ));
    };
    if session.expired() {
        PairingSession::clear();
        bail!(crate::out::fail(
            "pairing code expired",
            format!("start a new one: call setup with {{\"server\": \"{server}\"}}"),
        ));
    }
    if session.server != server {
        bail!(crate::out::fail(
            format!("the pending pairing is for {}, not {server}", session.server),
            format!(
                "call setup with {{\"server\": \"{}\", \"complete\": true}} to finish it, or start a new one for {server}",
                session.server
            ),
        ));
    }

    let client = crate::http::client();
    let deadline = session.expires_at.min(unix_now() + COMPLETE_POLL_SECS);
    loop {
        match auth::poll_pairing(&client, server, &session.device_code).await {
            PairingPoll::Approved { token, scope, project_id } => {
                let mut store = CredentialStore::load();
                store.upsert(server, ServerCredential { token: Some(token), scope: Some(scope), ..Default::default() });
                store.save()?;
                PairingSession::clear();
                let bound = crate::project_config::set_server(Path::new("."), server)?;
                let identity = identity_of(server).await;
                let mut payload = json!({
                    "state": "configured",
                    "server": server,
                    "l8b_toml": if bound { format!("l8b.toml (server bound to {server})") } else { format!("l8b.toml (already bound to {server})") },
                    "next": "Ready — verify with the `doctor` tool, then `deploy`.",
                });
                if let Some(id) = identity {
                    payload["identity"] = id;
                }
                if let Some(p) = project_id {
                    payload["token_project"] = json!(p);
                }
                return emit(out, &payload);
            }
            PairingPoll::Denied => {
                PairingSession::clear();
                bail!(crate::out::fail(
                    "pairing was denied on the server",
                    format!("start a new one: call setup with {{\"server\": \"{server}\"}}"),
                ));
            }
            PairingPoll::Expired => {
                PairingSession::clear();
                bail!(crate::out::fail(
                    "pairing code expired",
                    format!("start a new one: call setup with {{\"server\": \"{server}\"}}"),
                ));
            }
            PairingPoll::Pending => {
                if unix_now() >= deadline {
                    return emit(
                        out,
                        &json!({
                            "state": "pairing_pending",
                            "server": server,
                            "approval_url": session.approval_url(),
                            "next": "Not approved yet — remind the user to open approval_url, then call setup with {\"server\": <url>, \"complete\": true} again.",
                        }),
                    );
                }
                tokio::time::sleep(std::time::Duration::from_secs(session.interval)).await;
            }
        }
    }
}

/// Validate the stored login for `server` and bind this workspace to it.
async fn bind(server: &str, out: &Out) -> Result<()> {
    let auth_header = CredentialStore::load().get(server).and_then(|c| c.auth_header());
    let Some(auth_header) = auth_header else {
        bail!(crate::out::fail(
            format!("not logged in to {server} — nothing to bind"),
            format!("log in first: call setup with {} to pair", pair_call(server)),
        ));
    };
    let client = auth::client_for(auth_header)?;
    let who = auth::api_get(&client, server, "/whoami").await.map_err(|e| {
        // keep the credential: a cookie login may just have expired; re-pairing replaces it
        crate::out::fail(
            format!("stored credential for {server} was rejected: {e}"),
            format!("pair again: call setup with {}", pair_call(server)),
        )
    })?;
    let bound = crate::project_config::set_server(Path::new("."), server)?;
    emit(out, &bound_payload(server, bound, &who))
}

fn bound_payload(server: &str, bound: bool, who: &serde_json::Value) -> serde_json::Value {
    let mut payload = json!({
        "state": "configured",
        "server": server,
        "l8b_toml": if bound { format!("l8b.toml (server bound to {server})") } else { format!("l8b.toml (already bound to {server})") },
        "next": "Ready — verify with the `doctor` tool, then `deploy`.",
    });
    payload["identity"] = identity_json(who);
    if who["kind"] == "token" && who["scope"] == "read" {
        payload["next"] =
            "This token is read-only — deploying needs `deploy` scope or higher. Verify access with the `doctor` tool."
                .into();
    }
    payload
}

/// Best-effort /whoami for the stored credential; None (with no failure) when unreachable.
async fn identity_of(server: &str) -> Option<serde_json::Value> {
    let auth_header = CredentialStore::load().get(server).and_then(|c| c.auth_header())?;
    let client = auth::client_for(auth_header).ok()?;
    let who = auth::api_get(&client, server, "/whoami").await.ok()?;
    Some(identity_json(&who))
}

fn identity_json(who: &serde_json::Value) -> serde_json::Value {
    if who["kind"].as_str() == Some("token") {
        json!({
            "kind": "token",
            "name": who["name"].as_str().unwrap_or("unnamed"),
            "scope": who["scope"].as_str().unwrap_or("?"),
            "project_id": who["project_id"].as_str(),
        })
    } else {
        json!({"kind": "session", "username": who["username"].as_str().unwrap_or("?")})
    }
}

/// JSON payload out; human mode gets a two-line summary.
fn emit(out: &Out, payload: &serde_json::Value) -> Result<()> {
    out.ok(payload);
    if !out.json {
        println!("state: {}", payload["state"].as_str().unwrap_or("?"));
        if let Some(url) = payload["approval_url"].as_str() {
            println!("approval_url: {url}");
        }
        println!("next: {}", payload["next"].as_str().unwrap_or("?"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(server: &str, expires_at: i64) -> PairingSession {
        PairingSession {
            server: server.into(),
            device_code: "dc".into(),
            user_code: "L8B-ABC".into(),
            interval: 3,
            expires_at,
            setup_code: None,
        }
    }

    #[test]
    fn compute_state_matrix() {
        let logins = vec!["https://a.io".to_string(), "https://b.io".to_string()];
        let one = vec!["https://solo.io".to_string()];
        let pending = session("https://new.io", unix_now() + 600);

        assert_eq!(
            compute_state(Some("https://a.io/"), &logins, None),
            SetupState::Configured { server: "https://a.io".into() }
        );
        assert_eq!(
            compute_state(Some("https://d.io"), &logins, None),
            SetupState::Misconfigured { server: "https://d.io".into() }
        );
        assert_eq!(
            compute_state(None, &logins, Some(&pending)),
            SetupState::PairingPending { server: "https://new.io".into() }
        );
        assert_eq!(compute_state(None, &one, None), SetupState::NeedsBinding { server: "https://solo.io".into() });
        assert_eq!(compute_state(None, &logins, None), SetupState::Ambiguous { choices: logins.clone() });
        assert_eq!(compute_state(None, &[], None), SetupState::Unconfigured);
        // An expired pairing is as good as none.
        let expired = session("https://new.io", unix_now() - 1);
        assert_eq!(compute_state(None, &[], Some(&expired)), SetupState::Unconfigured);
    }

    #[test]
    fn next_instructions_embed_the_tool_call() {
        assert!(next_instruction(&SetupState::Unconfigured).contains("{\"server\": \"<url>\"}"));
        assert!(
            next_instruction(&SetupState::Misconfigured { server: "https://d.io".into() })
                .contains("{\"server\": \"https://d.io\"}")
        );
        assert!(
            next_instruction(&SetupState::PairingPending { server: "https://new.io".into() })
                .contains("\"complete\": true")
        );
        assert!(
            next_instruction(&SetupState::NeedsBinding { server: "https://solo.io".into() })
                .contains("\"action\": \"bind\"")
        );
        assert!(
            next_instruction(&SetupState::Ambiguous { choices: vec!["https://a.io".to_string()] })
                .contains("https://a.io")
        );
        assert!(next_instruction(&SetupState::Configured { server: "https://a.io".into() }).contains("`doctor`"));
    }

    #[test]
    fn next_instructions_pair_and_never_take_a_token() {
        let unconfigured = next_instruction(&SetupState::Unconfigured);
        assert!(unconfigured.contains("{\"server\": \"<url>\"}"));
        assert!(unconfigured.contains("\"setup_code\": \"<code>\""));
        assert!(unconfigured.contains("Installing a LiteBin server"));

        let misconfigured = next_instruction(&SetupState::Misconfigured { server: "https://d.io".into() });
        assert!(misconfigured.contains("{\"server\": \"https://d.io\"}"));

        // Pairing is the only way in: an agent is never handed a token to store.
        assert!(!unconfigured.contains("\"token\"") && !misconfigured.contains("\"token\""));
    }

    #[test]
    fn setup_code_is_required_only_on_a_server_with_no_admin() {
        assert_eq!(setup_code_to_attach(false, None, "https://a.io").unwrap(), None);
        assert_eq!(setup_code_to_attach(false, Some("CODE"), "https://a.io").unwrap(), None);
        assert_eq!(setup_code_to_attach(true, Some(" CODE "), "https://a.io").unwrap().as_deref(), Some("CODE"));

        let err = setup_code_to_attach(true, Some("  "), "https://a.io").unwrap_err();
        let (message, hint) = crate::out::split_hint(&err);
        assert!(message.contains("https://a.io has no admin account yet"), "{message}");
        let hint = hint.expect("the error names the call to make");
        assert!(hint.contains("{\"server\": \"<url>\", \"setup_code\": \"<code>\"}"), "{hint}");
    }

    #[test]
    fn a_fresh_server_gets_an_approval_link_that_also_creates_the_admin() {
        let mut fresh = session("https://new.io", unix_now() + 600);
        fresh.setup_code = Some("SETUPCODE".into());
        assert_eq!(fresh.approval_url(), "https://new.io/connect?code=L8B-ABC&setup_code=SETUPCODE");
        let next = pairing_next(&fresh);
        assert!(next.contains("no admin account yet"), "{next}");
        assert!(next.contains("\"complete\": true"), "{next}");

        let claimed = session("https://new.io", unix_now() + 600);
        assert_eq!(claimed.approval_url(), "https://new.io/connect?code=L8B-ABC");
        assert!(pairing_next(&claimed).contains("logged into the LiteBin dashboard"));
    }

    /// One-shot server answering one GET with `status`/`body`; returns its base URL and the request head.
    fn serve_get(status: &'static str, body: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut sock, _) = listener.accept().unwrap();
            let (mut head, mut buf) = (Vec::new(), [0u8; 1024]);
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..n]);
            }
            // Informational only: a test that drops the receiver must still get its response.
            let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
            write!(
                sock,
                "{status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (base, rx)
    }

    #[tokio::test]
    async fn fresh_server_is_detected_from_its_setup_check() {
        let (base, request) = serve_get("HTTP/1.1 200 OK", r#"{"needs_setup":true}"#);
        assert!(server_needs_setup(&base).await);
        assert!(request.recv().unwrap().starts_with("GET /auth/setup HTTP/1.1"));

        let (base, _) = serve_get("HTTP/1.1 200 OK", r#"{"needs_setup":false}"#);
        assert!(!server_needs_setup(&base).await);
    }

    #[tokio::test]
    async fn an_unanswerable_setup_check_does_not_block_pairing() {
        for (status, body) in
            [("HTTP/1.1 404 Not Found", ""), ("HTTP/1.1 200 OK", "not json"), ("HTTP/1.1 200 OK", "{}")]
        {
            let (base, _) = serve_get(status, body);
            assert!(!server_needs_setup(&base).await);
        }
    }

    #[test]
    fn bound_payload_reports_the_stored_identity() {
        let who = json!({"kind": "token", "name": "installer", "scope": "admin", "project_id": null});
        let payload = bound_payload("https://a.io", true, &who);
        assert_eq!(payload["state"], "configured");
        assert_eq!(payload["server"], "https://a.io");
        assert_eq!(payload["l8b_toml"], "l8b.toml (server bound to https://a.io)");
        assert_eq!(payload["identity"]["scope"], "admin");
        assert_eq!(payload["identity"]["name"], "installer");
        assert!(payload["next"].as_str().unwrap().contains("then `deploy`"));

        let read_only = json!({"kind": "token", "name": "viewer", "scope": "read", "project_id": null});
        let payload = bound_payload("https://a.io", false, &read_only);
        assert!(payload["l8b_toml"] == "l8b.toml (already bound to https://a.io)");
        assert!(payload["next"].as_str().unwrap().contains("read-only"), "{}", payload["next"]);

        let session = json!({"kind": "session", "username": "admin"});
        assert!(bound_payload("https://a.io", true, &session)["next"].as_str().unwrap().contains("then `deploy`"));
    }
}
