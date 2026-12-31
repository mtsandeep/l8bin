use std::path::Path;

use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::Input;
use indicatif::{ProgressBar, ProgressStyle};

use super::flow::ProjectInfo;

pub(super) fn spinner(template: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::default_spinner().template(template).unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

static BUILDKIT_STOP: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

fn run_buildkit_stop() {
    let _ = std::process::Command::new("docker")
        .args(["stop", "buildkit"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Starts the stop early, so it overlaps upload and start. `silent` when live status lines
/// own the terminal.
pub(super) fn start_buildkit_stop(silent: bool) {
    let Ok(mut slot) = BUILDKIT_STOP.lock() else { return };
    if slot.is_none() {
        if !silent {
            println!("  🧹 Stopping BuildKit...");
        }
        *slot = Some(std::thread::spawn(run_buildkit_stop));
    }
}

pub(super) fn stop_buildkit() {
    let begun = BUILDKIT_STOP.lock().ok().and_then(|mut slot| slot.take());
    match begun {
        Some(handle) => {
            let _ = handle.join();
        }
        None => {
            println!("  🧹 Stopping BuildKit...");
            run_buildkit_stop();
        }
    }
}

pub(super) async fn resolve_live_url(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    api_url: Option<&str>,
    api_custom_domain: Option<&str>,
) -> String {
    // Custom domain first; older servers don't send the fact, so look it up.
    if let Some(d) = api_custom_domain.map(str::trim).filter(|d| !d.is_empty()) {
        return format!("https://{d}");
    }
    if let Some(url) = crate::auth::custom_domain_url(client, server, project_id).await {
        return url;
    }
    if let Some(url) = api_url {
        let url = url.trim();
        if !url.is_empty() && !url.contains("https://https://") && !url.contains(".https://") {
            if url.starts_with("http://") || url.starts_with("https://") {
                return url.to_string();
            }
            return format!("https://{}", url);
        }
    }
    let domain = crate::auth::fetch_platform_domain(client, server).await;
    crate::auth::project_live_url(project_id, &domain)
}

pub(super) fn resolve_node_name<'a>(nodes: &'a [crate::auth::NodeInfo], node_id: Option<&str>) -> Option<&'a str> {
    let id = node_id?;
    nodes.iter().find(|n| n.id == id).map(|n| n.name.as_str()).filter(|name| !name.is_empty())
}

pub(super) fn show_env_path(server: &str, project_id: &str, node_id: Option<&str>, node_name: Option<&str>) {
    let is_local = server.contains("localhost") || server.contains("127.0.0.1");
    let (home_prefix, sep) = if is_local {
        let sep = std::path::MAIN_SEPARATOR;
        let prefix = dirs::home_dir()
            .map(|h| format!("{}{sep}litebin", h.display()))
            .unwrap_or_else(|| format!("~{sep}litebin"));
        (prefix, sep)
    } else {
        ("~/litebin".to_string(), '/')
    };
    let home_env = format!("{home_prefix}{sep}projects{sep}{project_id}{sep}.env");
    let rel_env = format!(".{sep}litebin{sep}projects{sep}{project_id}{sep}.env");
    let node_label = match node_id {
        None | Some("local") => "local",
        Some(id) => node_name.filter(|s| !s.is_empty()).unwrap_or(id),
    };
    println!("  {} Runtime secrets on node: {}", "🔒".dimmed(), node_label.cyan());
    println!("     {} {}", home_env.yellow(), "OR".dimmed());
    println!("     {}", rel_env.yellow());
    println!("     {}", "(based on your installation)".dimmed());
    if node_id.is_some() && node_id != Some("local") {
        println!("     {}", "Edit this file on the selected agent node before continuing.".dimmed());
    }
}

pub(super) fn project_is_staged(project: &ProjectInfo) -> bool {
    project.is_staged || project.public_stats.as_ref().map(|ps| !ps.image.is_empty()).unwrap_or(false)
}

pub(super) fn short_image(image: &str) -> String {
    let hash = image.strip_prefix("sha256:").unwrap_or(image);
    if hash.len() > 12 { hash[..12].to_string() } else { hash.to_string() }
}

// Nanoseconds blocked on the user at prompts. Process-wide: one ship per process.
static PAUSED_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Nested pauses join the open one rather than stacking.
static PAUSE_OPENED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn paused_nanos() -> u64 {
    PAUSED_NANOS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Runs a prompt with the ship clock paused.
pub(super) fn pausing<T>(prompt: impl FnOnce() -> T) -> T {
    let _pause = pause();
    prompt()
}

pub(super) fn pause() -> PauseGuard {
    let mut opened = PAUSE_OPENED.lock().unwrap_or_else(|e| e.into_inner());
    let outermost = opened.is_none();
    if outermost {
        *opened = Some(std::time::Instant::now());
    }
    PauseGuard(outermost)
}

pub(super) struct PauseGuard(bool);

impl Drop for PauseGuard {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let mut opened = PAUSE_OPENED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(since) = opened.take() {
            let elapsed = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            PAUSED_NANOS.fetch_add(elapsed, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Ship time: wall-clock less time blocked on the user.
#[derive(Clone, Copy, Debug)]
pub(super) struct ShipTimer {
    started: std::time::Instant,
    finished: Option<std::time::Instant>,
    paused_at_start: u64,
    pub build: std::time::Duration,
    pub upload: std::time::Duration,
    pub start: std::time::Duration,
    /// Real time those phases took, which is less than their sum when builds and uploads overlap.
    timed: std::time::Duration,
}

impl Default for ShipTimer {
    fn default() -> Self {
        Self {
            started: std::time::Instant::now(),
            finished: None,
            paused_at_start: paused_nanos(),
            build: std::time::Duration::ZERO,
            upload: std::time::Duration::ZERO,
            start: std::time::Duration::ZERO,
            timed: std::time::Duration::ZERO,
        }
    }
}

impl ShipTimer {
    pub(super) fn add_build(&mut self, d: std::time::Duration) {
        self.build += d;
        self.timed += d;
    }

    pub(super) fn add_upload(&mut self, d: std::time::Duration) {
        self.upload += d;
        self.timed += d;
    }

    /// Several services, each with its build and upload time. One uploads while the next
    /// builds, so the sums can exceed `elapsed`, the real time for all of them.
    pub(super) fn add_services(
        &mut self,
        times: &[(std::time::Duration, std::time::Duration)],
        elapsed: std::time::Duration,
    ) {
        self.build += sum_as_shown(times.iter().map(|(build, _)| *build));
        self.upload += sum_as_shown(times.iter().map(|(_, upload)| *upload));
        self.timed += elapsed;
    }

    pub(super) fn add_start(&mut self, d: std::time::Duration) {
        self.start += d;
        self.timed += d;
    }

    /// The app is live.
    pub(super) fn finish(&mut self) {
        self.finished = Some(std::time::Instant::now());
    }

    // Everything outside the timed phases.
    pub(super) fn other(&self) -> std::time::Duration {
        self.active().saturating_sub(self.timed)
    }

    pub(super) fn total(&self) -> std::time::Duration {
        self.timed + self.other()
    }

    fn active(&self) -> std::time::Duration {
        let until = self.finished.unwrap_or_else(std::time::Instant::now);
        let paused = paused_nanos().saturating_sub(self.paused_at_start);
        until.duration_since(self.started).saturating_sub(std::time::Duration::from_nanos(paused))
    }

    /// Plain-text `(total, detail)` breakdown for the post-deploy summary.
    /// Returns `None` when no active phase was timed.
    pub(super) fn summary_parts(&self) -> Option<(String, String)> {
        breakdown(self.total(), self.build, self.upload, self.start, self.other())
    }
}

/// Sum in whole seconds, so it matches the per-service times on screen.
fn sum_as_shown(times: impl Iterator<Item = std::time::Duration> + Clone) -> std::time::Duration {
    let secs = times.clone().map(|d| d.as_secs()).sum();
    if secs == 0 { times.sum() } else { std::time::Duration::from_secs(secs) }
}

// `other` only shows once it rounds to a second.
fn breakdown(
    total: std::time::Duration,
    build: std::time::Duration,
    upload: std::time::Duration,
    start: std::time::Duration,
    other: std::time::Duration,
) -> Option<(String, String)> {
    if total.is_zero() {
        return None;
    }
    let mut active: Vec<(&str, std::time::Duration)> = Vec::new();
    if !build.is_zero() {
        active.push(("build", build));
    }
    if !upload.is_zero() {
        active.push(("upload", upload));
    }
    if !start.is_zero() {
        active.push(("start", start));
    }
    if other >= std::time::Duration::from_secs(1) {
        active.push(("other", other));
    }
    let detail = if active.len() == 1 {
        String::new()
    } else {
        active.iter().map(|(name, d)| format!("{name} {}", format_elapsed(*d))).collect::<Vec<_>>().join(" · ")
    };
    Some((format_elapsed(total), detail))
}

pub(super) fn format_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        return "<1s".to_string();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        if s > 0 {
            format!("{h}h{m}m{s}s")
        } else if m > 0 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else if m > 0 {
        if s > 0 { format!("{m}m{s}s") } else { format!("{m}m") }
    } else {
        format!("{s}s")
    }
}

fn elapsed_icon(d: std::time::Duration) -> &'static str {
    if d < std::time::Duration::from_secs(120) { "⚡" } else { "🕒" }
}

fn print_elapsed_line(timer: Option<&ShipTimer>) {
    let Some(t) = timer else {
        return;
    };
    let Some((total, detail)) = t.summary_parts() else {
        return;
    };
    let icon = elapsed_icon(t.total());
    if detail.is_empty() {
        println!("  {icon} Shipped in {total}");
    } else {
        println!("  {icon} Shipped in {total}  {}", format!("({detail})").dimmed());
    }
}

pub(super) fn print_live_url(url: &str, https: Option<&crate::https::Https>, timer: Option<&ShipTimer>) {
    println!();
    println!("  {} Live at: {}", "🌐".dimmed(), url.green().bold());
    for line in https.iter().flat_map(|https| https.lines()) {
        println!("  {line}");
    }
    print_elapsed_line(timer);
    println!();
}

pub(super) fn print_no_managed_url(timer: Option<&ShipTimer>) {
    println!();
    println!("  {} No managed URL (background project)", "⚙".dimmed());
    print_elapsed_line(timer);
    println!();
}

pub(super) fn resolve_app_port(project_dir: &Path, port_override: Option<u16>) -> Result<u16> {
    if let Some(p) = port_override {
        return Ok(p);
    }
    if super::detect_compose_file(project_dir).is_some() {
        return Ok(0);
    }

    let detected = std::fs::read_to_string(project_dir.join("Dockerfile"))
        .map(|content| litebin_common::types::detect_exposed_ports(&content))
        .unwrap_or_default();
    match detected.as_slice() {
        [single] => {
            println!("  {} Detected exposed port {}", "::".dimmed(), single);
            Ok(*single)
        }
        [first, rest @ ..] => {
            let all: Vec<String> = std::iter::once(first).chain(rest.iter()).map(|p| p.to_string()).collect();
            println!("  {} Detected ports: {} — using {}", "::".dimmed(), all.join(", "), first);
            Ok(*first)
        }
        [] => {
            let input: String = Input::new().with_prompt("App port").default("3000".to_string()).interact_text()?;
            input.parse::<u16>().context("Port must be a number (1-65535)")
        }
    }
}

pub(super) fn print_compose_build_summary(compose: &serde_yaml::Value, build_infos: &[super::build_upload::BuildInfo]) {
    if build_infos.is_empty() {
        return;
    }

    let total_services = compose.get("services").and_then(|s| s.as_mapping()).map(|m| m.len()).unwrap_or(0);
    let pull_count = total_services.saturating_sub(build_infos.len());
    let pull_info = if pull_count > 0 {
        format!(" ({} pre-built will be pulled by orchestrator)", pull_count)
    } else {
        String::new()
    };
    println!("  {} Found {} services — building {}{}", "🐳".dimmed(), total_services, build_infos.len(), pull_info);
}

pub(super) fn print_building_services(build_infos: &[super::build_upload::BuildInfo]) {
    if !build_infos.is_empty() {
        println!("  {} Building {} service(s)...", "🔨".dimmed(), build_infos.len());
    }
}

/// Detect compose file in the given directory. Returns the filename or None.
pub fn detect_compose_file(project_dir: &Path) -> Option<&'static str> {
    litebin_common::types::find_compose_file(project_dir)
}

/// All compose file candidates: the well-known names first (preference
/// order), then `docker-compose.*` / `compose.*` variants (override files
/// excluded — they merge, they are not standalone stacks).
pub fn detect_compose_files(project_dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = litebin_common::types::COMPOSE_FILE_NAMES
        .iter()
        .filter(|p| project_dir.join(p).exists())
        .map(|s| s.to_string())
        .collect();
    if let Ok(entries) = std::fs::read_dir(project_dir) {
        let mut variants: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| {
                (n.starts_with("docker-compose.") || n.starts_with("compose."))
                    && (n.ends_with(".yml") || n.ends_with(".yaml"))
                    && !n.starts_with("docker-compose.override.")
                    && !files.contains(n)
            })
            .collect();
        variants.sort();
        files.extend(variants);
    }
    files
}

/// Which compose file a deploy uses: an explicit override, else the stored
/// `compose` choice, else the first well-known name.
pub fn resolve_compose_files(project_dir: &Path, compose_override: Option<&[String]>) -> Option<Vec<String>> {
    let overrides: Vec<String> =
        compose_override.map(|v| v.iter().filter(|s| !s.is_empty()).cloned().collect()).unwrap_or_default();
    if !overrides.is_empty() {
        return Some(overrides);
    }
    if let Some(stored) = crate::project_config::load_merged(project_dir).compose {
        let existing: Vec<String> = stored.into_iter().filter(|f| project_dir.join(f).exists()).collect();
        if !existing.is_empty() {
            return Some(existing);
        }
    }
    detect_compose_file(project_dir).map(|f| vec![f.to_string()])
}

/// Compose merge rules: mappings merge recursively, anything else in the
/// later file replaces the earlier value (ports, lists, scalars).
fn merge_compose_value(base: &mut serde_yaml::Value, over: &serde_yaml::Value) {
    match (base.as_mapping_mut(), over.as_mapping()) {
        (Some(b), Some(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(existing) => merge_compose_value(existing, v),
                    None => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        _ => *base = over.clone(),
    }
}

/// Read and merge compose files in order into one document.
pub(super) fn load_compose_files(project_dir: &Path, names: &[String]) -> Result<serde_yaml::Value> {
    let label = if names.len() == 1 { names[0].clone() } else { format!("{} (merged in order)", names.join(" + ")) };
    println!("  {} Found {} — deploying as multi-service", "🐳".dimmed(), label.cyan());
    parse_merged_compose_files(project_dir, names)
}

/// Read and merge compose files in order into one document, without output.
pub(super) fn parse_merged_compose_files(project_dir: &Path, names: &[String]) -> Result<serde_yaml::Value> {
    let mut merged: Option<serde_yaml::Value> = None;
    for name in names {
        let raw = std::fs::read_to_string(project_dir.join(name)).with_context(|| format!("failed to read {name}"))?;
        let value: serde_yaml::Value = serde_yaml::from_str(&raw).with_context(|| format!("failed to parse {name}"))?;
        match &mut merged {
            None => merged = Some(value),
            Some(m) => merge_compose_value(m, &value),
        }
    }
    merged.ok_or_else(|| anyhow::anyhow!("no compose files given"))
}

/// One `env_file:` reference collected from a compose file.
pub(super) struct EnvFileRef {
    pub name: String,
    /// `required: true` (the compose default) — a missing file fails the start.
    pub required: bool,
}

/// Collect all `env_file:` paths referenced by any service, deduped in
/// first-seen order with `./` stripped. Handles the string form, the
/// list-of-strings form, and the long `{ path, required }` entries.
pub(super) fn collect_env_file_refs(compose: &serde_yaml::Value) -> Vec<EnvFileRef> {
    let mut refs: Vec<EnvFileRef> = Vec::new();
    let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
        return refs;
    };
    for (_name, svc) in services {
        let Some(env_file) = svc.get("env_file") else { continue };
        match env_file {
            serde_yaml::Value::String(p) => push_env_file_ref(&mut refs, p, true),
            serde_yaml::Value::Sequence(list) => {
                for item in list {
                    match item {
                        serde_yaml::Value::String(p) => push_env_file_ref(&mut refs, p, true),
                        serde_yaml::Value::Mapping(m) => {
                            if let Some(p) = m.get(serde_yaml::Value::String("path".into())).and_then(|v| v.as_str()) {
                                let required = m
                                    .get(serde_yaml::Value::String("required".into()))
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(true);
                                push_env_file_ref(&mut refs, p, required);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    refs
}

fn push_env_file_ref(refs: &mut Vec<EnvFileRef>, p: &str, required: bool) {
    let name = p.trim().trim_start_matches("./").to_string();
    if !name.is_empty() && !refs.iter().any(|r| r.name == name) {
        refs.push(EnvFileRef { name, required });
    }
}

/// Docker platform string for a node's `uname -m` architecture.
pub fn platform_for_arch(arch: &str) -> String {
    match arch {
        "aarch64" => "linux/arm64".to_string(),
        "x86_64" => "linux/amd64".to_string(),
        other => format!("linux/{other}"),
    }
}

/// Resolve the target Docker platform string from a list of nodes.
pub fn resolve_platform(nodes: &[crate::auth::NodeInfo], node_id: Option<&str>) -> Option<String> {
    let arch = match node_id {
        Some(id) => nodes.iter().find(|n| n.id == id).and_then(|n| n.architecture.as_deref()),
        // No node choice means the deploy lands on the master.
        None => {
            nodes.iter().find(|n| n.id == "local").or_else(|| nodes.first()).and_then(|n| n.architecture.as_deref())
        }
    };
    arch.map(platform_for_arch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::NodeInfo;
    use litebin_common::types::NodeStatus;

    #[test]
    fn compose_candidates_and_resolution() {
        let dir = std::env::temp_dir().join(format!("l8b-compose-{}-{}", "detect", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["docker-compose.yml", "docker-compose.staging.yml", "docker-compose.override.yml", "README.md"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }

        let candidates = detect_compose_files(&dir);
        assert_eq!(candidates, vec!["docker-compose.yml", "docker-compose.staging.yml"]);

        // Default: the well-known name. Override: the flag(s), then the stored choice.
        let well_known = vec!["docker-compose.yml".to_string()];
        assert_eq!(resolve_compose_files(&dir, None), Some(well_known));
        let pick = vec!["docker-compose.staging.yml".to_string()];
        assert_eq!(resolve_compose_files(&dir, Some(&pick)), Some(pick.clone()));
        crate::project_config::set_compose(&dir, "docker-compose.staging.yml").unwrap();
        assert_eq!(resolve_compose_files(&dir, None), Some(pick));

        // Merged files: mappings deep-merge, later lists/scalars replace.
        std::fs::write(
            dir.join("docker-compose.base.yml"),
            "services:
  api:
    image: old
    environment:
      A: 1
      B: 2
    ports: [\"3000\"]
  worker:
    image: w
",
        )
        .unwrap();
        std::fs::write(
            dir.join("docker-compose.over.yml"),
            "services:
  api:
    image: new
    environment:
      B: 9
    ports: [\"3000:3000\"]
",
        )
        .unwrap();
        let merged =
            load_compose_files(&dir, &["docker-compose.base.yml".into(), "docker-compose.over.yml".into()]).unwrap();
        let api = &merged["services"]["api"];
        assert_eq!(api["image"].as_str(), Some("new"));
        assert_eq!(api["environment"]["A"].as_i64(), Some(1));
        assert_eq!(api["environment"]["B"].as_i64(), Some(9));
        assert_eq!(api["ports"].as_sequence().unwrap().len(), 1);
        assert_eq!(merged["services"]["worker"]["image"].as_str(), Some("w"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn node(id: &str, arch: Option<&str>, recommended: bool) -> NodeInfo {
        NodeInfo {
            id: id.to_string(),
            name: id.to_string(),
            status: NodeStatus::Online,
            architecture: arch.map(str::to_string),
            recommended: Some(recommended),
            public_ip: None,
        }
    }

    #[test]
    fn platform_follows_explicit_node() {
        let nodes = vec![node("local", Some("x86_64"), false), node("armbox", Some("aarch64"), false)];
        assert_eq!(resolve_platform(&nodes, Some("armbox")).as_deref(), Some("linux/arm64"));
    }

    #[test]
    fn unspecified_node_builds_for_master_not_recommended() {
        let nodes = vec![node("armbox", Some("aarch64"), true), node("local", Some("x86_64"), false)];
        assert_eq!(resolve_platform(&nodes, None).as_deref(), Some("linux/amd64"));
    }

    #[test]
    fn arch_maps_to_docker_platform() {
        assert_eq!(platform_for_arch("aarch64"), "linux/arm64");
        assert_eq!(platform_for_arch("x86_64"), "linux/amd64");
        assert_eq!(platform_for_arch("armv7l"), "linux/armv7l");
    }

    #[test]
    fn format_elapsed_variants() {
        use std::time::Duration;
        assert_eq!(format_elapsed(Duration::from_millis(400)), "<1s");
        assert_eq!(format_elapsed(Duration::from_secs(8)), "8s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m");
        assert_eq!(format_elapsed(Duration::from_secs(151)), "2m31s");
        assert_eq!(format_elapsed(Duration::from_secs(3600)), "1h");
        assert_eq!(format_elapsed(Duration::from_secs(3660)), "1h1m");
        assert_eq!(format_elapsed(Duration::from_secs(3665)), "1h1m5s");
    }

    #[test]
    fn ship_timer_summary_parts() {
        use std::time::Duration;
        let s = Duration::from_secs;
        let zero = Duration::ZERO;

        assert_eq!(breakdown(zero, zero, zero, zero, zero), None);
        assert_eq!(
            breakdown(s(151), s(112), s(31), s(8), zero),
            Some(("2m31s".into(), "build 1m52s · upload 31s · start 8s".into()))
        );
        assert_eq!(breakdown(s(8), zero, zero, s(8), zero), Some(("8s".into(), String::new())));

        // `other` hides under a second.
        assert_eq!(
            breakdown(s(11), s(5), zero, s(6), Duration::from_millis(999)),
            Some(("11s".into(), "build 5s · start 6s".into()))
        );
        assert_eq!(
            breakdown(s(13), s(5), zero, s(6), s(2)),
            Some(("13s".into(), "build 5s · start 6s · other 2s".into()))
        );

        assert_eq!(elapsed_icon(Duration::from_secs(119)), "⚡");
        assert_eq!(elapsed_icon(Duration::from_secs(120)), "🕒");
    }

    #[test]
    fn ship_timer_sums_overlapping_services() {
        use std::time::Duration;
        let ms = Duration::from_millis;

        let mut timer = ShipTimer::default();
        timer.add_services(&[(ms(8900), ms(30900)), (ms(11900), ms(6900))], ms(44000));
        timer.add_start(ms(8000));
        assert_eq!((timer.build, timer.upload), (ms(19000), ms(36000)));
        assert_eq!(timer.timed, ms(52000));

        assert_eq!(sum_as_shown([ms(400), ms(300)].into_iter()), ms(700));
    }

    // Shares process-wide pause state, so the pause checks sit in one test.
    #[test]
    fn ship_timer_skips_prompts_and_stops_when_finished() {
        use std::time::Duration;

        let timer = ShipTimer::default();
        pausing(|| std::thread::sleep(Duration::from_millis(60)));
        assert!(timer.other() < Duration::from_millis(30));

        // Nested pauses must not stack: ~60ms, not ~120ms.
        let before = paused_nanos();
        {
            let _outer = pause();
            let _inner = pause();
            std::thread::sleep(Duration::from_millis(60));
        }
        assert!(paused_nanos() - before < 100_000_000);

        let mut timer = ShipTimer::default();
        timer.finish();
        std::thread::sleep(Duration::from_millis(60));
        assert!(timer.total() < Duration::from_millis(30));
    }
}
