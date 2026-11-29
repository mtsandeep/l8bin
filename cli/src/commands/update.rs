//! `l8b update` and `l8b version` — check for stable updates and self-update CLI, master, or agents.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use colored::Colorize;
use sha2::{Digest, Sha256};

use crate::auth;
use crate::config;
use litebin_common::version::{RELEASES_DOWNLOAD_BASE, fetch_latest_stable_release, is_newer_stable};

fn cli_asset_name() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("l8b-x86_64-linux"),
        ("linux", "aarch64") => Ok("l8b-aarch64-linux"),
        ("macos", "x86_64") => Ok("l8b-x86_64-macos"),
        ("macos", "aarch64") => Ok("l8b-aarch64-macos"),
        ("windows", "x86_64") => Ok("l8b-x86_64-windows.exe"),
        (os, arch) => bail!("unsupported platform for CLI self-update: {os}/{arch}"),
    }
}

pub async fn latest_stable_within(secs: u64) -> Option<litebin_common::version::LatestRelease> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(secs)).build().ok()?;
    fetch_latest_stable_release(&client).await.ok()
}

fn resolve_client(server_flag: Option<&str>, token_flag: Option<&str>) -> Result<(reqwest::Client, String)> {
    let cfg = config::CliConfig::load(server_flag, token_flag);
    let server =
        cfg.server.map(|s| config::normalize_server(&s)).context("no server configured — run 'l8b login' first")?;
    let store = config::CredentialStore::load();
    let cred = store.get(&server);
    let auth_val = if let Some(tok) = cfg.token.or_else(|| cred.and_then(|c| c.token.clone())) {
        format!("Bearer {tok}")
    } else if let Some(cookie) = cred.and_then(|c| c.cookie.clone()) {
        cookie
    } else {
        bail!("not authenticated for {server} — run 'l8b login' first");
    };
    let client = auth::client_for(auth_val)?;
    Ok((client, server))
}

pub async fn fetch_server_updates(
    server_flag: Option<&str>,
    token_flag: Option<&str>,
    force: bool,
) -> Option<serde_json::Value> {
    let (client, server) = resolve_client(server_flag, token_flag).ok()?;
    let path = if force { "/updates?force=true" } else { "/updates" };
    auth::api_get(&client, &server, path).await.ok()
}

pub async fn version_cmd(server_flag: Option<&str>, token_flag: Option<&str>) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let latest = latest_stable_within(3).await;
    if let Some(ref rel) = latest
        && is_newer_stable(current, &rel.version)
    {
        println!("l8b v{}  {}", current, format!("(update available: v{} — run 'l8b update')", rel.version).yellow());
    } else {
        println!("l8b v{}", current);
    }

    if let Some(u) = fetch_server_updates(server_flag, token_flag, false).await {
        let srv_ver = u["current_version"].as_str().unwrap_or("?");
        let srv_avail = u["update_available"].as_bool().unwrap_or(false);
        let updating = u["updating"].as_bool().unwrap_or(false);
        let pending_restart = u["pending_restart"].as_bool().unwrap_or(false);
        let latest_ver = u["latest_version"].as_str();
        if updating {
            println!("Server v{}  {}", srv_ver.cyan(), "(update in progress)".yellow());
        } else if pending_restart {
            println!(
                "Server v{}  {}",
                srv_ver.cyan(),
                "(restart pending — run 'l8b update --server --restart-only')".yellow()
            );
        } else if srv_avail && let Some(lv) = latest_ver {
            println!("Server v{}  {}", srv_ver.cyan(), format!("(update available: v{})", lv).yellow());
        } else {
            println!("Server v{}", srv_ver.cyan());
        }
    }
    Ok(())
}

pub struct UpdateArgs {
    pub check: bool,
    pub server: bool,
    pub agent: Option<String>,
    pub all_agents: bool,
    pub restart: bool,
    pub restart_only: bool,
}

pub async fn run(args: UpdateArgs, server_flag: Option<&str>, token_flag: Option<&str>) -> Result<()> {
    if args.check {
        return check_only(server_flag, token_flag).await;
    }

    if args.server {
        return update_server(args.restart, args.restart_only, server_flag, token_flag).await;
    }

    if args.all_agents {
        return update_all_agents(args.restart, args.restart_only, server_flag, token_flag).await;
    }

    if let Some(ref target) = args.agent {
        return update_single_agent(target, args.restart, args.restart_only, server_flag, token_flag).await;
    }

    self_update_cli().await
}

async fn check_only(server_flag: Option<&str>, token_flag: Option<&str>) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    println!("  {} v{}", "CLI:".dimmed(), current.cyan());
    if let Some(rel) = latest_stable_within(5).await {
        if is_newer_stable(current, &rel.version) {
            println!(
                "    {} v{}  ({})",
                "Update available:".yellow(),
                rel.version.green(),
                "run 'l8b update'".dimmed()
            );
        } else {
            println!("    {}", "Up to date.".green());
        }
    } else {
        println!("    {}", "Could not reach GitHub releases.".dimmed());
    }

    if let Some(u) = fetch_server_updates(server_flag, token_flag, true).await {
        let srv_ver = u["current_version"].as_str().unwrap_or("?");
        println!("  {} v{}", "Server:".dimmed(), srv_ver.cyan());
        if u["updating"].as_bool().unwrap_or(false) {
            println!("    {}", "Update in progress.".yellow());
        } else if u["pending_restart"].as_bool().unwrap_or(false) {
            println!("    {}  ({})", "Restart pending.".yellow(), "run 'l8b update --server --restart-only'".dimmed());
        } else if u["update_available"].as_bool().unwrap_or(false)
            && let Some(lv) = u["latest_version"].as_str()
        {
            println!(
                "    {} v{}  ({})",
                "Update available:".yellow(),
                lv.green(),
                "run 'l8b update --server'".dimmed()
            );
        } else {
            println!("    {}", "Up to date.".green());
        }

        if let Some(agents) = u["agents"].as_array()
            && !agents.is_empty()
        {
            println!("  {}", "Agents:".dimmed());
            for a in agents {
                let name = a["name"].as_str().unwrap_or("?");
                let ver = a["current_version"].as_str().unwrap_or("?");
                let avail = a["update_available"].as_bool().unwrap_or(false);
                let updating = a["updating"].as_bool().unwrap_or(false);
                let pending = a["pending_restart"].as_bool().unwrap_or(false);
                if updating {
                    println!("    {} v{}  {}", name.cyan(), ver.dimmed(), "(updating...)".yellow());
                } else if pending {
                    println!("    {} v{}  {}", name.cyan(), ver.dimmed(), "(restart pending)".yellow());
                } else if avail {
                    println!("    {} v{}  {}", name.cyan(), ver.dimmed(), "(update available)".yellow());
                } else {
                    println!("    {} v{}  {}", name.cyan(), ver.dimmed(), "(up to date)".green());
                }
            }
        }
    }

    Ok(())
}

async fn self_update_cli() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
    let rel = fetch_latest_stable_release(&client).await.context("failed to check GitHub latest release")?;

    if !is_newer_stable(current, &rel.version) {
        println!("l8b v{} is already up to date (latest stable: v{}).", current, rel.version);
        return Ok(());
    }

    let asset = cli_asset_name()?;
    let base = format!("{RELEASES_DOWNLOAD_BASE}/{}", rel.tag);
    println!("Updating l8b from v{} to v{} ({})...", current, rel.version.green(), asset);

    let checksums_text = client
        .get(format!("{base}/checksums.txt"))
        .header(reqwest::header::USER_AGENT, concat!("litebin/", env!("CARGO_PKG_VERSION")))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    let expected_sha = checksums_text
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let file = parts.next()?;
            if file.ends_with(asset) { Some(hash.to_string()) } else { None }
        })
        .with_context(|| format!("checksum for '{asset}' not found in checksums.txt"))?;

    let bytes = client
        .get(format!("{base}/{asset}"))
        .header(reqwest::header::USER_AGENT, concat!("litebin/", env!("CARGO_PKG_VERSION")))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        bail!("SHA-256 mismatch for {asset} (expected {expected_sha}, got {actual_sha})");
    }

    let exe = std::env::current_exe().context("cannot locate current executable path")?;
    let parent = exe.parent().context("executable has no parent directory")?;
    let tmp = parent.join(format!(".l8b-update-{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes).with_context(|| format!("failed to write {}", tmp.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &exe)?;
    }

    #[cfg(windows)]
    {
        let backup = exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&backup);
        std::fs::rename(&exe, &backup).context("failed to move running l8b.exe aside")?;
        if let Err(e) = std::fs::rename(&tmp, &exe) {
            let _ = std::fs::rename(&backup, &exe);
            return Err(e.into());
        }
    }

    println!("{} Updated l8b to v{}.", "✔".green(), rel.version);
    Ok(())
}

async fn update_server(
    restart: bool,
    restart_only: bool,
    server_flag: Option<&str>,
    token_flag: Option<&str>,
) -> Result<()> {
    let (client, server) = resolve_client(server_flag, token_flag)?;
    if restart_only {
        let resp = auth::api_post_json(&client, &server, "/updates/master/restart", &serde_json::json!({})).await?;
        println!(
            "{} Master restart triggered on {} ({}).",
            "✔".green(),
            server.cyan(),
            resp["status"].as_str().unwrap_or("restarting")
        );
        println!("  {}", "The orchestrator & dashboard will restart in ~30–60s.".dimmed());
        return Ok(());
    }

    let resp =
        auth::api_post_json(&client, &server, "/updates/master", &serde_json::json!({ "restart": restart })).await?;
    let status = resp["status"].as_str().unwrap_or(if restart { "restarting" } else { "staging" });
    if restart {
        println!("{} Master update & restart triggered on {} ({}).", "✔".green(), server.cyan(), status);
        println!("  {}", "The orchestrator & dashboard will restart in ~30–60s.".dimmed());
    } else {
        println!("{} Master update is staging on {} ({}).", "✔".green(), server.cyan(), status);
        println!("  {}", "Once staging completes, apply it with: l8b update --server --restart-only".dimmed());
    }
    Ok(())
}

async fn update_single_agent(
    target: &str,
    restart: bool,
    restart_only: bool,
    server_flag: Option<&str>,
    token_flag: Option<&str>,
) -> Result<()> {
    let (client, server) = resolve_client(server_flag, token_flag)?;
    let updates = auth::api_get(&client, &server, "/updates").await?;
    let agents = updates["agents"].as_array().cloned().unwrap_or_default();
    let matched = agents
        .iter()
        .find(|a| {
            a["id"].as_str() == Some(target) || a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(target))
        })
        .with_context(|| format!("agent '{target}' not found"))?;
    let id = matched["id"].as_str().context("missing agent id")?;
    let name = matched["name"].as_str().unwrap_or(id);

    if restart_only {
        auth::api_post_json(&client, &server, &format!("/nodes/{id}/restart"), &serde_json::json!({})).await?;
        println!("{} Restart triggered for agent '{}' ({}).", "✔".green(), name.cyan(), id);
        return Ok(());
    }

    auth::api_post_json(&client, &server, &format!("/nodes/{id}/update"), &serde_json::json!({ "restart": restart }))
        .await?;
    if restart {
        println!("{} Update & restart triggered for agent '{}' ({}).", "✔".green(), name.cyan(), id);
    } else {
        println!("{} Update is staging for agent '{}' ({}).", "✔".green(), name.cyan(), id);
        println!("  {}", format!("Apply once staged with: l8b update --agent {name} --restart-only").dimmed());
    }
    Ok(())
}

async fn update_all_agents(
    restart: bool,
    restart_only: bool,
    server_flag: Option<&str>,
    token_flag: Option<&str>,
) -> Result<()> {
    let (client, server) = resolve_client(server_flag, token_flag)?;
    let updates = auth::api_get(&client, &server, "/updates?force=true").await?;
    let agents = updates["agents"].as_array().cloned().unwrap_or_default();
    let targets: Vec<_> = agents
        .iter()
        .filter(|a| {
            a["status"].as_str() == Some("online")
                && if restart_only {
                    a["pending_restart"].as_bool() == Some(true)
                } else {
                    a["update_available"].as_bool() == Some(true)
                }
        })
        .collect();
    if targets.is_empty() {
        println!(
            "{}",
            if restart_only {
                "No online agents have a staged restart pending."
            } else {
                "All online agents are up to date."
            }
        );
        return Ok(());
    }
    for a in targets {
        let id = a["id"].as_str().unwrap_or_default();
        let name = a["name"].as_str().unwrap_or(id);
        let res = if restart_only {
            auth::api_post_json(&client, &server, &format!("/nodes/{id}/restart"), &serde_json::json!({})).await
        } else {
            auth::api_post_json(
                &client,
                &server,
                &format!("/nodes/{id}/update"),
                &serde_json::json!({ "restart": restart }),
            )
            .await
        };
        match res {
            Ok(_) => {
                let verb = if restart_only {
                    "Restart triggered"
                } else if restart {
                    "Update & restart triggered"
                } else {
                    "Update staging"
                };
                println!("{} {} for agent '{}'.", "✔".green(), verb, name.cyan());
            }
            Err(e) => println!("{} Failed for agent '{}': {e}", "✗".red(), name.cyan()),
        }
    }
    Ok(())
}
