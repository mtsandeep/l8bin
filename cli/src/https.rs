//! The certificate of a project's URL: ask for it when a build starts, report on it at the end.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use serde::Deserialize;

/// Usually takes a few seconds. Past this it finishes without us.
pub const WAIT_MAX: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Status {
    Ready,
    Pending,
    Dns {
        #[serde(default)]
        expected_ip: Option<String>,
        #[serde(default)]
        found_ips: Vec<String>,
    },
    Failed,
    #[serde(other)]
    None,
}

/// The certificate of a project's URL.
pub struct Https {
    host: String,
    status: Status,
    waited: Duration,
}

/// Tell the server that a build starts, so it can get the certificate meanwhile. Nothing waits
/// for this: if it doesn't arrive, the server starts when the deploy does.
pub fn begin(client: &reqwest::Client, server: &str, project_id: &str, node_id: Option<&str>) {
    let request = client
        .post(format!("{}/projects/{project_id}/https", server.trim_end_matches('/')))
        .json(&serde_json::json!({ "node_id": node_id }));
    tokio::spawn(async move {
        let _ = request.send().await;
    });
}

/// Wait up to `max` for the certificate. `None` if there is nothing to say: no HTTPS to
/// set up, or a server that predates this.
pub async fn wait(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    max: Duration,
    quiet: bool,
) -> Option<Https> {
    let started = Instant::now();
    let mut spinner = None;
    let result = loop {
        let (host, status) = fetch(client, server, project_id).await?;
        let waited = started.elapsed();
        if status != Status::Pending || waited >= max {
            break Https { host, status, waited };
        }
        if !quiet && spinner.is_none() {
            spinner = Some(start_spinner(&host));
        }
        tokio::time::sleep(POLL).await;
    };
    if let Some(spinner) = spinner {
        spinner.finish_and_clear();
    }
    (result.status != Status::None).then_some(result)
}

async fn fetch(client: &reqwest::Client, server: &str, project_id: &str) -> Option<(String, Status)> {
    let path = format!("/projects/{project_id}/https");
    let json = match crate::auth::api_get(client, server, &path).await {
        Ok(json) => json,
        // Caddy can drop a connection while it takes on the new route.
        Err(_) => {
            tokio::time::sleep(POLL).await;
            crate::auth::api_get(client, server, &path).await.ok()?
        }
    };
    let host = json["host"].as_str()?.to_string();
    Some((host, serde_json::from_value(json).ok()?))
}

fn start_spinner(host: &str) -> ProgressBar {
    let text = format!("App is running. Setting up HTTPS for {host}, usually under a minute...");
    if !std::io::stdout().is_terminal() {
        println!("  {text}");
        return ProgressBar::hidden();
    }
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} {wide_msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    spinner.set_message(text);
    spinner.enable_steady_tick(Duration::from_millis(100));
    spinner
}

impl Https {
    /// For `--json`.
    pub fn label(&self) -> &'static str {
        match self.status {
            Status::Ready => "ready",
            Status::Pending => "pending",
            Status::Dns { .. } => "dns",
            Status::Failed => "failed",
            Status::None => "none",
        }
    }

    /// First line with its mark, then any details.
    pub fn lines(&self) -> Vec<String> {
        let host = &self.host;
        let (mark, lines) = match &self.status {
            Status::Ready => {
                let secs = self.waited.as_secs();
                let took = if secs > 0 { format!(" ({secs}s after the app)") } else { String::new() };
                ("✔".green(), vec![format!("HTTPS ready{took}")])
            }
            Status::Pending => (
                "◌".yellow(),
                vec![
                    "HTTPS is still being set up and will finish by itself.".to_string(),
                    "If your browser shows a security warning, wait a moment and refresh.".to_string(),
                ],
            ),
            Status::Dns { expected_ip, found_ips } => {
                let record = match expected_ip {
                    Some(ip) => format!("an A record for {host} with the value {ip}"),
                    None => format!("an A record for {host} with this server's public IP"),
                };
                let lines = if found_ips.is_empty() {
                    vec![
                        format!("HTTPS can't be set up yet: {host} has no DNS record."),
                        format!("Add {record}. HTTPS then follows by itself."),
                    ]
                } else {
                    vec![
                        format!(
                            "HTTPS isn't set up yet: {host} points to {}, not to this server.",
                            found_ips.join(", ")
                        ),
                        format!("Set {record}. HTTPS then follows by itself."),
                        "If that address is a proxy or CDN in front of this server, you can ignore this.".to_string(),
                    ]
                };
                ("!".yellow(), lines)
            }
            Status::Failed => (
                "!".yellow(),
                vec![
                    format!("HTTPS isn't ready: the certificate request for {host} failed."),
                    "Check that ports 80 and 443 are open to the internet. Opening the link tries again.".to_string(),
                ],
            ),
            Status::None => return Vec::new(),
        };
        lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| if i == 0 { format!("{mark} {line}") } else { format!("  {}", line.dimmed()) })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: serde_json::Value) -> Status {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn reads_every_status_and_ignores_unknown_ones() {
        assert_eq!(parse(json!({"host": "a.b", "status": "ready"})), Status::Ready);
        assert_eq!(
            parse(json!({"host": "a.b", "status": "dns", "expected_ip": "203.0.113.1", "found_ips": []})),
            Status::Dns { expected_ip: Some("203.0.113.1".into()), found_ips: vec![] }
        );
        assert_eq!(parse(json!({"host": "a.b", "status": "something_new"})), Status::None);
    }

    #[test]
    fn missing_dns_names_the_record_to_add() {
        let https = Https {
            host: "demo.example.com".into(),
            status: Status::Dns { expected_ip: Some("203.0.113.1".into()), found_ips: vec![] },
            waited: Duration::ZERO,
        };
        let text = https.lines().join("\n");
        assert!(text.contains("demo.example.com has no DNS record"), "{text}");
        assert!(text.contains("203.0.113.1"), "{text}");
    }
}
