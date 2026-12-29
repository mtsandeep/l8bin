/// Resolve a compose.yaml by replacing `build:` directives with `image:` using the
/// actual image from each running container — the same transformation `l8b ship` does.
///
/// For services that have `build:` but no `image:`, we look up the container's
/// current image (from docker inspect) and inject it. The `build:` key is removed.
/// Services that already have `image:` are left untouched.
///
/// Returns `(yaml, warning)` — the warning is set when the original file could
/// not be parsed: it is stored verbatim (the adoption never needed to parse
/// it), but the first redeploy will fail on it, and the user must know.
pub(super) fn resolve_compose_yaml(
    raw: String,
    containers: &[litebin_common::scan::ScanContainer],
    env_map: &std::collections::HashMap<String, Vec<String>>,
) -> (String, Option<String>) {
    // Build lookup maps from scan data
    let image_map: std::collections::HashMap<&str, &str> =
        containers.iter().map(|c| (c.service_name.as_str(), c.image.as_str())).collect();

    // Map: (service_name, container_destination) → absolute host source
    // Used to rewrite relative bind mounts to absolute paths.
    let bind_mount_map: std::collections::HashMap<(&str, &str), &str> = containers
        .iter()
        .flat_map(|c| {
            c.volumes.iter().filter_map(move |v| {
                if v.volume_type == "bind" {
                    Some((c.service_name.as_str(), v.destination.as_str(), v.source.as_str()))
                } else {
                    None
                }
            })
        })
        .map(|(svc, dest, src)| ((svc, dest), src))
        .collect();

    // Map: (service_name, container_destination) → the running container's
    // actual Docker volume name. Compose scopes the spec source at creation
    // (`pgdata` in the file is the volume `demo-multi_pgdata` on the node),
    // so the stored file must reference the real name for the
    // `x-litebin.adopted-volumes` match to work.
    let volume_name_map: std::collections::HashMap<(&str, &str), &str> = containers
        .iter()
        .flat_map(|c| {
            c.volumes.iter().filter_map(move |v| {
                if v.volume_type == "volume" {
                    Some((c.service_name.as_str(), v.destination.as_str(), v.source.as_str()))
                } else {
                    None
                }
            })
        })
        .map(|(svc, dest, name)| ((svc, dest), name))
        .collect();

    let mut compose: serde_yaml::Value = match serde_yaml::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            // On Windows, compose files may have unescaped backslashes in quoted
            // strings (e.g. "D:\dev\foo:/bar").  Retry with backslashes normalized.
            let normalized = raw.replace('\\', "/");
            match serde_yaml::from_str(&normalized) {
                Ok(v) => v,
                Err(e2) => {
                    tracing::warn!(error = %e, retry_error = %e2, "resolve: failed to parse compose YAML, storing as-is");
                    return (
                        raw,
                        Some(
                            "the original compose.yaml could not be parsed — it is stored as-is and the first redeploy will fail until it is fixed"
                                .to_string(),
                        ),
                    );
                }
            }
        }
    };

    let services = match compose.get_mut("services").and_then(|s| s.as_mapping_mut()) {
        Some(m) => m,
        None => return (serde_yaml::to_string(&compose).unwrap_or(raw), None),
    };

    for (svc_key, svc_val) in services.iter_mut() {
        let svc_name = svc_key.as_str().unwrap_or_default();
        let svc_map = match svc_val.as_mapping_mut() {
            Some(m) => m,
            None => continue,
        };

        // ── Replace build: → image: ────────────────────────────────────────
        let has_build = svc_map.contains_key(serde_yaml::Value::String("build".into()));
        let has_image = svc_map.contains_key(serde_yaml::Value::String("image".into()));

        if has_build
            && !has_image
            && let Some(&image) = image_map.get(svc_name)
        {
            svc_map.remove(serde_yaml::Value::String("build".into()));
            svc_map.insert(serde_yaml::Value::String("image".into()), serde_yaml::Value::String(image.to_string()));
            tracing::info!(
                service = svc_name,
                image = image,
                "resolve: replaced build: with image: from running container"
            );
        }

        // ── Merge captured runtime env ─────────────────────────────────────
        // A flagged (recreated) service restarts from this file: env captured
        // from the running container fills keys the compose doesn't declare —
        // compose-declared keys win (docker precedence).
        if let Some(env_pairs) = env_map.get(svc_name) {
            merge_service_env(svc_map, env_pairs);
        }

        // ── Rewrite relative bind mounts → absolute paths ──────────────────
        // The original compose may have `./data:/var/lib/data` relative to its
        // own working dir.  When stored under projects/<id>/, those relatives
        // would point to the wrong place.  Docker inspect gives us the resolved
        // absolute host path, so we substitute it in.
        if let Some(volumes_val) = svc_map.get_mut(serde_yaml::Value::String("volumes".into()))
            && let Some(vols) = volumes_val.as_sequence_mut()
        {
            for vol_entry in vols.iter_mut() {
                // Handle both string form ("src:dst") and mapping form
                let source_key = serde_yaml::Value::String("source".into());
                let type_key = serde_yaml::Value::String("type".into());
                let target_key = serde_yaml::Value::String("target".into());
                let entry_type =
                    vol_entry.as_mapping().and_then(|m| m.get(&type_key)).and_then(|t| t.as_str()).map(str::to_string);

                if entry_type.as_deref() == Some("volume") {
                    // Long-form: { type: volume, source: "pgdata", target: "/data" }
                    // → the running container's actual volume name.
                    if let Some(m) = vol_entry.as_mapping_mut() {
                        let src = m.get(&source_key).and_then(|v| v.as_str()).map(|s| s.to_string());
                        let target = m.get(&target_key).and_then(|t| t.as_str()).map(|s| s.to_string());
                        if let (Some(ref src_str), Some(ref dest_str)) = (src, target)
                            && !src_str.starts_with('/')
                            && let Some(&real_name) = volume_name_map.get(&(svc_name, dest_str.as_str()))
                            && real_name != src_str
                        {
                            m.insert(source_key.clone(), serde_yaml::Value::String(real_name.to_string()));
                            tracing::debug!(
                                service = svc_name,
                                old = src_str,
                                new = real_name,
                                "resolve: rewrote named volume to the running container's volume name"
                            );
                        }
                    }
                } else if entry_type.as_deref() == Some("bind") {
                    // Long-form: { type: bind, source: "./data", target: "/var/lib/data" }
                    if let Some(m) = vol_entry.as_mapping_mut() {
                        let src = m.get(&source_key).and_then(|v| v.as_str()).map(|s| s.to_string());
                        let target = m.get(&target_key).and_then(|t| t.as_str()).map(|s| s.to_string());
                        if let Some(ref src_str) = src
                            && (src_str.starts_with('.') || src_str.starts_with(".."))
                            && let Some(ref dest_str) = target
                            && let Some(&abs_source) = bind_mount_map.get(&(svc_name, dest_str.as_str()))
                        {
                            let normalized = abs_source.replace('\\', "/");
                            m.insert(source_key.clone(), serde_yaml::Value::String(normalized));
                            tracing::debug!(
                                service = svc_name,
                                old = src_str,
                                new = abs_source,
                                "resolve: rewrote relative bind mount to absolute"
                            );
                        }
                    }
                } else {
                    // Short-form: "./data:/var/lib/data", "./data:/var/lib/data:rw",
                    // or a named volume ref "pgdata:/var/lib/postgresql/data".
                    let vol_str = vol_entry.as_str().map(|s| s.to_string());
                    if let Some(ref vol_s) = vol_str {
                        let parts: Vec<&str> = vol_s.splitn(2, ':').collect();
                        if parts.len() == 2 {
                            let src = parts[0];
                            let dest_parts: Vec<&str> = parts[1].split(':').collect();
                            let dest = dest_parts[0];
                            if src.starts_with('.') || src.starts_with("..") {
                                if let Some(&abs_source) = bind_mount_map.get(&(svc_name, dest)) {
                                    let normalized = abs_source.replace('\\', "/");
                                    let new_vol = format!("{}:{}", normalized, parts[1]);
                                    *vol_entry = serde_yaml::Value::String(new_vol);
                                    tracing::debug!(
                                        service = svc_name,
                                        old = src,
                                        new = abs_source,
                                        "resolve: rewrote relative bind mount to absolute"
                                    );
                                }
                            } else if is_named_volume_ref(src)
                                && let Some(&real_name) = volume_name_map.get(&(svc_name, dest))
                                && real_name != src
                            {
                                let new_vol = format!("{}:{}", real_name, parts[1]);
                                *vol_entry = serde_yaml::Value::String(new_vol);
                                tracing::debug!(
                                    service = svc_name,
                                    old = src,
                                    new = real_name,
                                    "resolve: rewrote named volume to the running container's volume name"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    record_adopted_volumes(&mut compose, containers);

    (serde_yaml::to_string(&compose).unwrap_or(raw), None)
}

/// Original named Docker volumes used by the adopted containers, recorded as
/// `x-litebin.adopted-volumes` so the run/persist paths mount them verbatim
/// (never scoped to `litebin_{project}_`) and project delete keeps them —
/// the data predates LiteBin and must survive recreates and removal.
fn adopted_volume_names(containers: &[litebin_common::scan::ScanContainer]) -> Vec<String> {
    let mut names: Vec<String> = containers
        .iter()
        .flat_map(|c| c.volumes.iter())
        .filter(|v| v.volume_type == "volume")
        .map(|v| v.source.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn record_adopted_volumes(compose: &mut serde_yaml::Value, containers: &[litebin_common::scan::ScanContainer]) {
    let names = adopted_volume_names(containers);
    if names.is_empty() {
        return;
    }
    if let Some(root) = compose.as_mapping_mut() {
        let list: Vec<serde_yaml::Value> = names.into_iter().map(serde_yaml::Value::String).collect();
        let key = serde_yaml::Value::String("x-litebin".into());
        // Merge into any existing x-litebin mapping instead of replacing it.
        let mut meta = root.get(&key).and_then(|v| v.as_mapping().cloned()).unwrap_or_default();
        meta.insert(serde_yaml::Value::String("adopted-volumes".into()), serde_yaml::Value::Sequence(list));
        root.insert(key, serde_yaml::Value::Mapping(meta));
    }
}

/// Merge `KEY=VALUE` pairs into a service's `environment:` (map or list
/// form). Keys the compose already declares win — docker precedence; new keys
/// are appended. `serde_yaml` quotes values on serialization as needed.
fn merge_service_env(svc_map: &mut serde_yaml::Mapping, env_pairs: &[String]) {
    let mut declared: std::collections::HashSet<String> = std::collections::HashSet::new();
    match svc_map.get(serde_yaml::Value::String("environment".into())) {
        Some(serde_yaml::Value::Mapping(env)) => {
            for key in env.keys() {
                if let Some(k) = key.as_str() {
                    declared.insert(k.to_string());
                }
            }
        }
        Some(serde_yaml::Value::Sequence(list)) => {
            for entry in list {
                if let Some(s) = entry.as_str()
                    && let Some((k, _)) = s.split_once('=')
                {
                    declared.insert(k.to_string());
                }
            }
        }
        _ => {}
    }

    let fresh: Vec<(String, String)> = env_pairs
        .iter()
        .filter_map(|pair| pair.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .filter(|(k, _)| !declared.contains(k))
        .collect();
    if fresh.is_empty() {
        return;
    }

    let env_value = svc_map
        .entry(serde_yaml::Value::String("environment".into()))
        .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    // Explicit null/scalar `environment:` declares nothing and cannot hold the
    // merged keys — replace it with a mapping instead of dropping them.
    if !env_value.is_mapping() && !env_value.is_sequence() {
        *env_value = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    if let Some(env) = env_value.as_mapping_mut() {
        for (k, v) in fresh {
            env.insert(serde_yaml::Value::String(k), serde_yaml::Value::String(v));
        }
    } else if let Some(list) = env_value.as_sequence_mut() {
        // List-form environment: append the new keys as KEY=VALUE entries.
        for (k, v) in fresh {
            list.push(serde_yaml::Value::String(format!("{k}={v}")));
        }
    }
}

/// Reconstruct a compose.yaml from container inspect data — the stored compose
/// for single-container (image-only) imports, and the fallback when a group's
/// compose.yaml is unreachable.
pub(super) fn reconstruct_compose_yaml(
    containers: &[litebin_common::scan::ScanContainer],
    env_map: &std::collections::HashMap<String, Vec<String>>,
) -> String {
    let mut yaml = String::from("services:\n");
    for c in containers {
        let name = if c.service_name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) {
            c.service_name.clone()
        } else {
            quote_yaml(&c.service_name)
        };
        yaml.push_str(&format!("  {name}:\n"));
        yaml.push_str(&format!("    image: {}\n", c.image));

        // Host networking — the only `--network` mode the engine supports;
        // other modes recreate on the managed bridge (not representable here).
        let is_host = c.network_mode.as_deref() == Some("host");
        if is_host {
            yaml.push_str("    network_mode: host\n");
        }

        // A missing `restart:` silently becomes `restart: no` at recreate —
        // carry the container's policy so `--restart` survives.
        if let Some(restart) = &c.restart {
            yaml.push_str(&format!("    restart: {}\n", quote_yaml(restart)));
        }

        // Labels, minus the reserved prefixes (the engine's own rule — a
        // stray `litebin.*` from `docker run --label` must not steer deploy
        // behavior). BTreeMap iteration is already sorted.
        let labels: Vec<(&String, &String)> = c
            .labels
            .iter()
            .filter(|(k, _)| !(k.starts_with("litebin.") || k.starts_with("com.docker.compose.")))
            .collect();
        if !labels.is_empty() {
            yaml.push_str("    labels:\n");
            for (k, v) in labels {
                yaml.push_str(&format!("      {}: {}\n", quote_yaml(k), quote_yaml(v)));
            }
        }

        // The container's command must survive the reconstruction — without
        // it, a recreated/redeployed service falls back to the image default
        // (e.g. a bare `sh` that exits immediately).
        if !c.entrypoint.is_empty() {
            let items: Vec<String> = c.entrypoint.iter().map(|s| quote_yaml(s)).collect();
            yaml.push_str(&format!("    entrypoint: [{}]\n", items.join(", ")));
        }
        if !c.cmd.is_empty() {
            let items: Vec<String> = c.cmd.iter().map(|s| quote_yaml(s)).collect();
            yaml.push_str(&format!("    command: [{}]\n", items.join(", ")));
        }

        // Recreate-consent services: runtime env captured from the running
        // container, so the recreated service keeps its configuration.
        if let Some(env_pairs) = env_map.get(&c.service_name) {
            let fresh: Vec<(&str, &str)> =
                env_pairs.iter().filter_map(|p| p.split_once('=')).filter(|(k, _)| !k.is_empty()).collect();
            if !fresh.is_empty() {
                yaml.push_str("    environment:\n");
                for (k, v) in fresh {
                    yaml.push_str(&format!("      {}: {}\n", quote_yaml(k), quote_yaml(v)));
                }
            }
        }

        // Ports (include all ports, not just externally published ones), with
        // the protocol — the scanner always fills it (default "tcp"), and a
        // dropped `/udp` silently binds TCP on recreate. Skipped for host
        // services: docker ignores `-p` under host networking and the create
        // path rejects ports there.
        if !is_host && !c.ports.is_empty() {
            yaml.push_str("    ports:\n");
            for p in &c.ports {
                let proto = if p.protocol.is_empty() { String::new() } else { format!("/{}", p.protocol) };
                if let Some(ext) = p.external {
                    yaml.push_str(&format!("      - \"{}:{}{proto}\"\n", ext, p.internal));
                } else {
                    yaml.push_str(&format!("      - \"{}{proto}\"\n", p.internal));
                }
            }
        }

        // Volumes — normalize Windows backslashes to forward slashes and quote
        // paths that contain colons (e.g. Windows paths like D:/foo:/bar)
        if !c.volumes.is_empty() {
            yaml.push_str("    volumes:\n");
            for v in &c.volumes {
                let source = v.source.replace('\\', "/");
                let spec = format!("{}:{}", source, v.destination);
                if spec.contains(':') && !spec.starts_with('"') {
                    yaml.push_str(&format!("      - \"{}\"\n", spec));
                } else {
                    yaml.push_str(&format!("      - {}\n", spec));
                }
            }
        }
    }

    // Same import metadata as the resolved path — adopted named volumes stay verbatim.
    let names = adopted_volume_names(containers);
    if !names.is_empty() {
        yaml.push_str("x-litebin:\n  adopted-volumes:\n");
        for name in names {
            yaml.push_str(&format!("    - {}\n", name));
        }
    }
    yaml
}

/// Quote a scalar for hand-written YAML (env keys and values).
fn quote_yaml(s: &str) -> String {
    let escaped =
        s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t");
    format!("\"{escaped}\"")
}

/// A short-form volume source that references a named Docker volume rather
/// than a host path ("pgdata" yes; "/data", "./data", "D:/data" no).
fn is_named_volume_ref(src: &str) -> bool {
    if src.is_empty() || src.starts_with('/') || src.starts_with('.') {
        return false;
    }
    // Windows drive path ("D:/data", "D:\data") — a bind, not a volume name.
    !(src.len() >= 2 && src.as_bytes()[1] == b':')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_container() -> litebin_common::scan::ScanContainer {
        litebin_common::scan::ScanContainer {
            container_id: "cid".into(),
            original_name: "demo-socket-docker-watch-1".into(),
            service_name: "docker-watch".into(),
            image: "docker:27-cli".into(),
            state: "running".into(),
            ports: vec![],
            volumes: vec![],
            suggested_public: false,
            image_is_local: false,
            cmd: vec![
                "sh".into(),
                "-c".into(),
                "while true; do echo \"[$(date +%T)] containers: $(docker ps -q | wc -l)\"; sleep 10; done".into(),
            ],
            entrypoint: vec!["docker-entrypoint.sh".into()],
            restart: None,
            network_mode: None,
            labels: std::collections::BTreeMap::new(),
            recreate_reasons: vec![],
            conversion_notes: vec![],
        }
    }

    /// The reconstructed compose must round-trip the container's command —
    /// losing it makes a recreated service fall back to the image default
    /// (a bare `sh` that exits immediately).
    #[test]
    fn reconstruct_carries_command_and_entrypoint() {
        let yaml = reconstruct_compose_yaml(&[watch_container()], &Default::default());
        let parsed = compose_bollard::ComposeParser::parse(&yaml).expect("reconstructed yaml parses");
        let svc = parsed.services.get("docker-watch").expect("service present");
        assert_eq!(
            svc.cmd_list().expect("command survived"),
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "while true; do echo \"[$(date +%T)] containers: $(docker ps -q | wc -l)\"; sleep 10; done".to_string(),
            ]
        );
        assert_eq!(svc.entrypoint_list().expect("entrypoint survived"), vec!["docker-entrypoint.sh".to_string()]);
    }

    #[test]
    fn reconstruct_escapes_multiline_env_values() {
        let mut c = watch_container();
        c.cmd = vec![];
        c.entrypoint = vec![];
        let mut env_map = std::collections::HashMap::new();
        env_map.insert("docker-watch".to_string(), vec!["CERT=line1\nline2".to_string()]);

        let yaml = reconstruct_compose_yaml(&[c], &env_map);
        let parsed = compose_bollard::ComposeParser::parse(&yaml).expect("multiline env parses");
        let svc = parsed.services.get("docker-watch").expect("service present");
        assert!(svc.env_list().iter().any(|e| e == "CERT=line1\nline2"), "env: {:?}", svc.env_list());
    }

    /// The published protocol must survive the reconstruction — a dropped
    /// `/udp` binds TCP on the first recreate, with no finding to warn.
    #[test]
    fn reconstruct_carries_port_protocol() {
        let mut c = watch_container();
        c.cmd = vec![];
        c.entrypoint = vec![];
        c.ports = vec![
            litebin_common::scan::ScannedPort { internal: 53, external: Some(53), protocol: "udp".into() },
            litebin_common::scan::ScannedPort { internal: 80, external: Some(8080), protocol: "tcp".into() },
            // Unpublished (expose-only) port, udp.
            litebin_common::scan::ScannedPort { internal: 51820, external: None, protocol: "udp".into() },
        ];

        let yaml = reconstruct_compose_yaml(&[c], &Default::default());
        let parsed = compose_bollard::ComposeParser::parse(&yaml).expect("udp ports parse");
        let svc = parsed.services.get("docker-watch").expect("service present");
        let ports = svc.ports.as_deref().expect("ports survived");
        assert!(ports.contains(&"53:53/udp".to_string()), "ports: {ports:?}");
        assert!(ports.contains(&"8080:80/tcp".to_string()), "ports: {ports:?}");
        assert!(ports.contains(&"51820/udp".to_string()), "ports: {ports:?}");
    }

    /// `--restart`, `--network host`, and `--label` must survive the
    /// reconstruction — each is silently lost otherwise, and the preview
    /// analyzes this very file, so no finding would ever warn.
    #[test]
    fn reconstruct_carries_restart_host_network_and_labels() {
        let mut c = watch_container();
        c.cmd = vec![];
        c.entrypoint = vec![];
        c.restart = Some("always".into());
        c.network_mode = Some("host".into());
        c.ports = vec![litebin_common::scan::ScannedPort { internal: 80, external: None, protocol: "tcp".into() }];
        c.labels = std::collections::BTreeMap::from([
            ("foo".into(), "bar".into()),
            // Reserved prefixes are filtered — they belong to the engine.
            ("litebin.public".into(), "true".into()),
            ("com.docker.compose.service".into(), "web".into()),
        ]);

        let yaml = reconstruct_compose_yaml(&[c], &Default::default());
        let parsed = compose_bollard::ComposeParser::parse(&yaml).expect("reconstructed yaml parses");
        let svc = parsed.services.get("docker-watch").expect("service present");
        assert_eq!(svc.restart.as_deref(), Some("always"));
        assert!(svc.uses_host_network(), "network_mode: host must survive");
        let labels = svc.labels_map();
        assert_eq!(labels.get("foo").map(String::as_str), Some("bar"));
        assert!(!labels.contains_key("litebin.public"), "reserved prefixes filtered");
        assert!(!labels.contains_key("com.docker.compose.service"), "reserved prefixes filtered");
        // Host services must not carry ports — the create path rejects them.
        assert!(svc.ports.is_none(), "ports must be omitted for host services");
    }

    /// The stored compose must reference the volume's real Docker name, or
    /// the adopted-volume metadata can never match the spec source.
    #[test]
    fn resolve_rewrites_named_volumes_to_running_container_names() {
        let mut c = watch_container();
        // The resolve maps are keyed by service name — match the compose below.
        c.service_name = "web".into();
        c.volumes = vec![
            litebin_common::scan::ScannedVolume {
                source: "demo-multi_pgdata".into(),
                destination: "/var/lib/postgresql/data".into(),
                volume_type: "volume".into(),
            },
            litebin_common::scan::ScannedVolume {
                source: "/srv/site".into(),
                destination: "/usr/share/nginx/html".into(),
                volume_type: "bind".into(),
            },
        ];
        let raw = r#"
services:
  web:
    image: nginx:alpine
    volumes:
      - pgdata:/var/lib/postgresql/data
      - /srv/site:/usr/share/nginx/html
volumes:
  pgdata:
"#;
        let (yaml, warning) = resolve_compose_yaml(raw.to_string(), &[c], &Default::default());
        assert!(warning.is_none(), "parseable compose must not warn: {warning:?}");
        let parsed = compose_bollard::ComposeParser::parse(&yaml).expect("resolved yaml parses");
        let svc = parsed.services.get("web").expect("service present");
        let vols = svc.volumes.as_deref().expect("volumes survived");
        assert!(vols.iter().any(|v| v == "demo-multi_pgdata:/var/lib/postgresql/data"), "volumes: {vols:?}");
        // Host binds are untouched by the volume-name rewrite.
        assert!(vols.iter().any(|v| v == "/srv/site:/usr/share/nginx/html"), "volumes: {vols:?}");
        // The adopted-volume block records the real names — and now the spec
        // source matches one of them.
        assert!(parsed.adopted_volume_names().contains("demo-multi_pgdata"));
    }

    /// An unparsable original compose is stored verbatim (the adoption never
    /// needed to parse it) — but with a warning, because the first redeploy
    /// fails on it and the user must see that up front.
    #[test]
    fn resolve_warns_when_the_original_compose_is_unparsable() {
        let raw = "services:\n  web:\n    image: [broken\n".to_string();
        let (yaml, warning) = resolve_compose_yaml(raw.clone(), &[watch_container()], &Default::default());
        assert_eq!(yaml, raw, "unparsable compose is stored verbatim");
        assert!(warning.is_some(), "the parse failure must surface to the user");
    }
}
