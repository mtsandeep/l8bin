use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::Select;

use super::ui::pausing;

fn expand_port_templates(port: &str) -> String {
    let mut out = String::new();
    let mut rest = port;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let Some(end_rel) = rest[start + 2..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let end = start + 2 + end_rel;
        let expr = &rest[start + 2..end];
        if let Some((_, default)) = expr.split_once(":-") {
            out.push_str(default);
        } else {
            out.push_str(&rest[start..=end]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_container_port(port_str: &str) -> Option<u16> {
    let expanded = expand_port_templates(port_str);
    let port_part = expanded.split('/').next().unwrap_or(expanded.as_str());
    let container_port = port_part.rsplit(':').next().unwrap_or(port_part);
    container_port.parse().ok()
}

fn service_has_public_label(svc: &serde_yaml::Value) -> bool {
    match svc.get("labels") {
        Some(serde_yaml::Value::Mapping(m)) => {
            m.keys().any(|k| k.as_str().map(|k| k == "litebin.public" || k.ends_with(".public")).unwrap_or(false))
        }
        Some(serde_yaml::Value::Sequence(seq)) => {
            seq.iter().any(|v| v.as_str().map(|s| s.contains("litebin.public")).unwrap_or(false))
        }
        _ => false,
    }
}

fn public_service_candidates(compose: &serde_yaml::Value) -> (Vec<(String, u16)>, bool, bool) {
    let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
        return (Vec::new(), false, false);
    };

    let mut has_public_label = false;
    let mut candidates: Vec<(String, u16)> = Vec::new();
    let mut has_well_known = false;

    for (svc_name, svc) in services {
        if service_has_public_label(svc) {
            has_public_label = true;
        }
        if let Some(port_list) = svc.get("ports").and_then(|p| p.as_sequence()) {
            for port_val in port_list {
                if let Some(port_str) = port_val.as_str()
                    && let Some(p) = parse_container_port(port_str)
                {
                    if p == 80 || p == 443 {
                        has_well_known = true;
                    }
                    if !candidates.iter().any(|(_, ep)| *ep == p) {
                        candidates.push((svc_name.as_str().unwrap_or_default().to_string(), p));
                    }
                }
            }
        }
    }

    (candidates, has_well_known, has_public_label)
}

fn ordered_candidates(compose: &serde_yaml::Value, current_public: Option<&str>) -> Option<Vec<(String, u16)>> {
    let (mut candidates, has_well_known, has_public_label) = public_service_candidates(compose);
    if has_public_label || has_well_known || candidates.len() <= 1 {
        return None;
    }
    if let Some(curr) = current_public
        && let Some(pos) = candidates.iter().position(|(name, _)| name == curr)
    {
        let current = candidates.remove(pos);
        candidates.insert(0, current);
    }
    Some(candidates)
}

fn format_candidate_label(name: &str, port: u16, current_public: Option<&str>) -> String {
    if current_public == Some(name) {
        format!("{name} (port {port}, current)")
    } else {
        format!("{name} (port {port})")
    }
}

/// Interactive public-service picker. Returns Some(name) when a label must be injected.
pub(super) fn pick_public_service(compose: &serde_yaml::Value, current_public: Option<&str>) -> Result<Option<String>> {
    let Some(candidates) = ordered_candidates(compose, current_public) else {
        return Ok(None);
    };

    let items: Vec<String> =
        candidates.iter().map(|(name, port)| format_candidate_label(name, *port, current_public)).collect();

    println!("  {} Multiple services expose ports — select the public service", "!".yellow());
    let selection = pausing(|| {
        Select::new().with_prompt("Public service (main subdomain entry point)").items(&items).default(0).interact()
    })?;

    Ok(Some(candidates[selection].0.clone()))
}

/// Non-interactive: auto-pick first candidate when ambiguous.
pub(super) fn auto_pick_public_service(compose: &serde_yaml::Value) -> Option<String> {
    let (candidates, has_well_known, has_public_label) = public_service_candidates(compose);
    if has_public_label || has_well_known || candidates.len() <= 1 {
        return None;
    }

    let (name, port) = &candidates[0];
    println!(
        "  {} Multiple services expose ports — auto-selecting {} (port {}) as public",
        "::".dimmed(),
        name.cyan(),
        port
    );
    Some(name.clone())
}

pub(super) fn inject_public_label(yaml: &str, service_name: &str) -> Result<String> {
    let mut doc: serde_yaml::Value =
        serde_yaml::from_str(yaml).with_context(|| "failed to parse compose YAML for label injection")?;

    if let Some(services) = doc.get_mut("services").and_then(|s| s.as_mapping_mut())
        && let Some(svc) = services.get_mut(serde_yaml::Value::String(service_name.to_string()))
        && let Some(svc_map) = svc.as_mapping_mut()
    {
        let labels = svc_map
            .entry(serde_yaml::Value::String("labels".to_string()))
            .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
        if let Some(labels_map) = labels.as_mapping_mut() {
            labels_map.insert(
                serde_yaml::Value::String("litebin.public".to_string()),
                serde_yaml::Value::String("true".to_string()),
            );
        }
    }

    serde_yaml::to_string(&doc).with_context(|| "failed to serialize compose YAML after label injection")
}

#[cfg(test)]
mod tests {
    use super::{format_candidate_label, ordered_candidates, parse_container_port};

    #[test]
    fn parses_container_port_with_env_default() {
        assert_eq!(parse_container_port("${BACKUP_PORT:-8787}"), Some(8787));
        assert_eq!(parse_container_port("127.0.0.1:${BACKUP_PORT:-8787}:8787/tcp"), Some(8787));
        assert_eq!(parse_container_port("4096"), Some(4096));
    }

    #[test]
    fn places_current_public_service_first_and_marks_it() {
        let yaml = r#"
services:
  manager:
    image: m
    ports: ["8787"]
  zerobyte:
    image: z
    ports: ["4096"]
"#;
        let doc: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let ordered = ordered_candidates(&doc, Some("zerobyte")).unwrap();
        assert_eq!(ordered[0].0, "zerobyte");
        assert_eq!(
            format_candidate_label(&ordered[0].0, ordered[0].1, Some("zerobyte")),
            "zerobyte (port 4096, current)"
        );
        assert_eq!(format_candidate_label(&ordered[1].0, ordered[1].1, Some("zerobyte")), "manager (port 8787)");
    }
}
