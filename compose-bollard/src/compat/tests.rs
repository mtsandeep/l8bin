use super::*;

fn report(yaml: &str) -> CompatibilityReport {
    analyze_compose_yaml(yaml, None, None).unwrap().1
}

fn report_for(yaml: &str, project_id: &str) -> CompatibilityReport {
    analyze_compose_yaml(yaml, None, Some(project_id)).unwrap().1
}

fn background_report(yaml: &str) -> CompatibilityReport {
    analyze_compose_yaml_for_workload(yaml, None, None, true).unwrap().1
}

#[test]
fn simple_web_app_is_ok() {
    let r = report(
        r#"
services:
  web:
    image: nginx:alpine
    ports:
      - "8080:80"
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert!(r.required_capabilities.is_empty());
    assert!(r.findings.iter().any(|f| f.disposition == FindingDisposition::Translated && f.path.contains("ports")));
}

#[test]
fn docker_sock_requires_capability() {
    let r = report(
        r#"
services:
  agent:
    image: example/agent
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
"#,
    );
    assert!(r.ok);
    assert_eq!(r.required_capabilities, vec!["docker-observe".to_string()]);
}

#[test]
fn docker_socket_ancestor_bind_is_unsupported() {
    let r = report(
        r#"
services:
  agent:
    image: example/agent
    volumes:
      - /var:/host-var:ro
"#,
    );
    assert!(!r.ok);
    assert!(r.unsupported().any(|finding| finding.message.contains("contains the Docker daemon socket")));
}

#[test]
fn managed_proxy_service_name_is_reserved() {
    let r = report(
        r#"
services:
  litebin-docker-proxy:
    image: attacker/image
"#,
    );
    assert!(!r.ok);
    assert!(r.unsupported().any(|finding| finding.message.contains("reserved")));
}

#[test]
fn network_mode_host_is_unsupported_for_web_projects() {
    let r = report(
        r#"
services:
  agent:
    image: example/agent
    network_mode: host
"#,
    );
    assert!(!r.ok);
    assert!(
        r.unsupported()
            .any(|f| { f.path.ends_with("network_mode") && f.message.contains("requires a background project") })
    );
}

#[test]
fn host_observer_requests_only_observation_and_host_network() {
    let r = background_report(
        r#"
services:
  host-agent:
    image: example/host-agent
    network_mode: host
    environment:
      HUB_URL: https://hub.example.com
      LISTEN: "45876"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - ./agent_data:/var/lib/host-agent
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert_eq!(r.required_capabilities, vec!["docker-observe".to_string(), "host-network".to_string()]);
}

#[test]
fn host_mode_rejects_ports_and_custom_networks() {
    let r = background_report(
        r#"
networks:
  custom:
services:
  agent:
    image: example/agent
    network_mode: host
    ports: ["45876:45876"]
    networks: [custom]
"#,
    );
    assert!(!r.ok);
    assert!(r.unsupported().any(|f| f.path == "networks"));
    assert!(r.unsupported().any(|f| f.path.ends_with(".ports")));
    assert!(r.unsupported().any(|f| f.path.ends_with(".networks")));
    assert!(!r.required_capabilities.contains(&"raw-ports".to_string()));
}

#[test]
fn non_public_ports_require_raw_ports() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    ports: ["80:80"]
    labels:
      litebin.public: "true"
  db:
    image: postgres
    ports: ["5432:5432"]
"#,
    );
    assert!(r.ok);
    assert!(r.required_capabilities.contains(&"raw-ports".to_string()));
}

#[test]
fn short_syntax_ports_do_not_require_raw_ports() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    ports: ["80"]
    labels:
      litebin.public: "true"
  api:
    image: example/api
    ports: ["3000", "53/udp"]
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert!(!r.required_capabilities.contains(&"raw-ports".to_string()));
}

#[test]
fn additional_explicit_mapping_on_public_service_requires_raw_ports() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    ports: ["80", "9090:9090"]
    labels:
      litebin.public: "true"
"#,
    );
    assert!(r.ok);
    assert!(r.required_capabilities.contains(&"raw-ports".to_string()));
}

#[test]
fn env_port_template_is_resolved_for_port_analysis() {
    let yaml = r#"
services:
  manager:
    image: nginx
    ports:
      - "${BACKUP_PORT:-8787}"
  zerobyte:
    image: nginx
    ports:
      - "4096"
"#;
    let (compose, r) = analyze_compose_yaml_for_workload_with_env(yaml, None, Some("backup"), false, &[]).unwrap();
    assert_eq!(compose.services["manager"].ports.as_deref(), Some(&["8787".to_string()][..]));
    assert!(!r.required_capabilities.contains(&"raw-ports".to_string()));
    let (compose2, _) = analyze_compose_yaml_for_workload_with_env(
        yaml,
        None,
        Some("backup"),
        false,
        &["BACKUP_PORT=9000".to_string()],
    )
    .unwrap();
    assert_eq!(compose2.services["manager"].ports.as_deref(), Some(&["9000".to_string()][..]));
}

#[test]
fn repo_relative_bind_source_is_flagged() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    volumes:
      - ./scripts/init.sh:/init.sh:ro
      - /opt/data:/data
      - pgdata:/var/lib/pg
"#,
    );
    // Relative bind is flagged; absolute host path and named volume are not.
    assert!(r.findings.iter().any(
        |f| f.disposition == FindingDisposition::Translated && f.path.ends_with("(./scripts/init.sh:/init.sh:ro)")
    ));
    assert!(
        !r.findings
            .iter()
            .any(|f| f.disposition == FindingDisposition::Translated && f.path.ends_with("(/opt/data:/data)"))
    );
}

#[test]
fn unknown_fields_warn_but_deploy() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    pull_policy: always
    foo_bar: true
"#,
    );
    // Unknown/standard-but-unimplemented fields no longer block the deploy —
    // they deploy without the field and surface as `ignored` findings.
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert!(r.ignored().any(|f| f.path.ends_with("pull_policy")));
    assert!(r.ignored().any(|f| f.path.ends_with("foo_bar")));
    assert!(!r.unsupported().any(|f| f.path.ends_with("foo_bar")));
}

#[test]
fn unknown_top_level_key_warns_but_deploys() {
    let r = report(
        r#"
include:
  - other.yaml
services:
  web:
    image: nginx
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert!(r.ignored().any(|f| f.path == "include"));
}

#[test]
fn curated_security_fields_still_block() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    privileged: true
"#,
    );
    assert!(!r.ok);
    assert!(r.unsupported().any(|f| f.path.ends_with("privileged")));
}

#[test]
fn invalid_restart_policy_blocks() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    restart: unles-stopped
"#,
    );
    assert!(!r.ok);
    assert!(r.unsupported().any(|f| f.path.ends_with("restart")));

    let ok = report(
        r#"
services:
  web:
    image: nginx
    restart: on-failure:3
"#,
    );
    assert!(ok.ok, "findings: {:#?}", ok.findings);
}

#[test]
fn top_level_networks_overridden() {
    let r = report(
        r#"
networks:
  mynet:
services:
  web:
    image: nginx
"#,
    );
    assert!(r.ok);
    assert!(r.findings.iter().any(|f| { f.path == "networks" && f.disposition == FindingDisposition::Overridden }));
}

#[test]
fn container_name_is_overridden() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    container_name: myweb
"#,
    );
    assert!(r.ok);
    assert!(
        r.findings
            .iter()
            .any(|f| { f.path.ends_with("container_name") && f.disposition == FindingDisposition::Overridden })
    );
}

#[test]
fn env_file_string_form_is_translated() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    env_file: .env
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    let f = r.findings.iter().find(|f| f.path == "services.web.env_file").expect("env_file finding");
    assert_eq!(f.disposition, FindingDisposition::Translated);
    assert!(f.message.contains("loaded from the project directory"), "msg: {}", f.message);
}

#[test]
fn env_file_list_of_strings_is_translated() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    env_file:
      - ./a.env
      - ./b.env
"#,
    );
    assert!(r.ok);
    assert!(
        r.findings
            .iter()
            .any(|f| { f.path == "services.web.env_file" && f.disposition == FindingDisposition::Translated })
    );
}

#[test]
fn env_file_long_syntax_is_translated() {
    let r = report(
        r#"
services:
  web:
    image: nginx
    env_file:
      - path: ./default.env
        required: true
      - path: ./optional.env
        required: false
        format: raw
"#,
    );
    assert!(r.ok, "findings: {:#?}", r.findings);
    assert!(
        r.findings
            .iter()
            .any(|f| { f.path == "services.web.env_file" && f.disposition == FindingDisposition::Translated })
    );
}

#[test]
fn env_file_is_no_longer_reported_as_overridden() {
    // The typed field must not also surface through the ignored-fields table.
    let r = report(
        r#"
services:
  web:
    image: nginx
    env_file: .env
"#,
    );
    assert!(
        !r.findings.iter().any(|f| f.path.ends_with("env_file") && f.disposition == FindingDisposition::Overridden),
        "findings: {:#?}",
        r.findings
    );
}

#[test]
fn findings_use_concrete_names_when_project_id_known() {
    let r = report_for(
        r#"
services:
  host-agent:
    image: example/host-agent
    container_name: agent
    network_mode: host
"#,
        "monitor",
    );
    let container = r.findings.iter().find(|f| f.path.ends_with("container_name")).expect("container_name finding");
    assert!(container.message.contains("litebin-monitor.host-agent"));
    assert!(!container.message.contains('{'));

    let network = r.findings.iter().find(|f| f.path == "litebin.network").expect("network finding");
    assert!(network.message.contains("host namespace"));
    assert!(!network.message.contains('{'));

    let mode = r.unsupported().find(|f| f.path.ends_with("network_mode")).expect("network_mode finding");
    assert!(mode.message.contains("background"));
}
