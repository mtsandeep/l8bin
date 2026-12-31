use super::*;

#[test]
fn classify_not_found() {
    let e = bollard::errors::Error::DockerResponseServerError { status_code: 404, message: "No such network".into() };
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::NotFound);
}

#[test]
fn classify_conflict() {
    let e = bollard::errors::Error::DockerResponseServerError {
        status_code: 409,
        message: "container already running".into(),
    };
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::Conflict);
}

#[test]
fn classify_forbidden() {
    let e = bollard::errors::Error::DockerResponseServerError {
        status_code: 403,
        message: "container already connected to network".into(),
    };
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::Forbidden);
}

#[test]
fn classify_server_error_as_other() {
    let e =
        bollard::errors::Error::DockerResponseServerError { status_code: 500, message: "internal server error".into() };
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::Other);
}

#[test]
fn classify_io_error_as_connection() {
    let e =
        bollard::errors::Error::IOError { err: std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused") };
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::Connection);
}

#[test]
fn classify_timeout() {
    let e = bollard::errors::Error::RequestTimeoutError;
    assert_eq!(DockerErrorKind::from_bollard_error(&e), DockerErrorKind::Timeout);
}

#[test]
fn classify_anyhow_wrapping_bollard() {
    let inner =
        bollard::errors::Error::DockerResponseServerError { status_code: 404, message: "No such container".into() };
    let anyhow_err: anyhow::Error = inner.into();
    assert_eq!(DockerErrorKind::from_anyhow(&anyhow_err), DockerErrorKind::NotFound);
}

#[test]
fn stopping_an_already_stopped_or_absent_container_is_idempotent() {
    for status_code in [304, 404] {
        let error = bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: "container is not running or does not exist".into(),
        };
        assert!(super::container::is_idempotent_container_stop_error(&error));
    }

    let error =
        bollard::errors::Error::DockerResponseServerError { status_code: 500, message: "daemon failure".into() };
    assert!(!super::container::is_idempotent_container_stop_error(&error));
}

#[test]
fn project_workload_identity_accepts_current_and_legacy_containers() {
    let labels = HashMap::from([("litebin.project_id".into(), "my-app".into())]);
    assert!(super::container::is_project_workload_container("my-app", &["/replacement-name".into()], Some(&labels),));
    assert!(super::container::is_project_workload_container("my-app", &["/litebin-my-app".into()], None,));
    assert!(super::container::is_project_workload_container("my-app", &["/litebin-my-app.worker".into()], None,));
}

#[test]
fn project_workload_identity_rejects_other_projects_and_managed_proxy() {
    let other_labels = HashMap::from([("litebin.project_id".into(), "my-app-2".into())]);
    assert!(!super::container::is_project_workload_container(
        "my-app",
        &["/litebin-my-app.worker".into()],
        Some(&other_labels),
    ));
    assert!(!super::container::is_project_workload_container("my-app", &["/litebin-my-app-2".into()], None,));
    assert!(!super::container::is_project_workload_container(
        "my-app",
        &["/litebin-my-app.litebin-docker-proxy".into()],
        None,
    ));
}

#[test]
fn raw_docker_socket_is_removed_from_workloads_even_when_read_only() {
    let binds = vec!["/var/run/docker.sock:/var/run/docker.sock:ro".to_string(), "litebin_data:/data".to_string()];
    let sanitized = super::container::sanitize_docker_socket_binds(&binds, false);
    assert_eq!(sanitized, vec!["litebin_data:/data"]);
}

#[test]
fn raw_docker_socket_is_retained_only_for_managed_proxy() {
    let binds = vec!["/var/run/docker.sock:/var/run/docker.sock".to_string()];
    assert_eq!(super::container::sanitize_docker_socket_binds(&binds, true), binds);
}

#[test]
fn ancestor_binds_that_expose_docker_socket_are_removed() {
    let binds = vec![
        "/:/host:ro".to_string(),
        "/var:/host-var".to_string(),
        "/var/run/..:/host-var-normalized".to_string(),
        "/safe:/safe".to_string(),
    ];
    let sanitized = super::container::sanitize_docker_socket_binds(&binds, false);
    assert_eq!(sanitized, vec!["/safe:/safe"]);
}

#[test]
fn unrelated_socket_names_are_not_removed() {
    let binds = vec!["/tmp/my-docker.sock:/tmp/docker.sock".to_string(), "/safe:/safe".to_string()];
    let sanitized = super::container::sanitize_docker_socket_binds(&binds, false);
    assert_eq!(sanitized, binds);
}

#[test]
fn managed_docker_host_replaces_compose_value_once() {
    let merged = super::container::merge_service_env(
        vec![
            "DOCKER_HOST=tcp://attacker:2375".into(),
            "KEEP=value".into(),
            "DOCKER_HOST=unix:///var/run/docker.sock".into(),
        ],
        &["DOCKER_HOST=tcp://litebin-docker-proxy:2375".into()],
        true,
    );
    assert_eq!(merged, vec!["KEEP=value", "DOCKER_HOST=tcp://litebin-docker-proxy:2375"]);
}

#[test]
fn full_project_cleanup_selects_workload_proxy_and_private_network() {
    let project_id = "generic-cleanup";
    let prefixes = super::container::project_cleanup_container_prefixes(project_id);
    let workload = crate::types::container_name(project_id, "collector", None);
    let proxy = crate::types::container_name(project_id, crate::types::DOCKER_PROXY_SERVICE, None);

    assert!(prefixes.iter().any(|prefix| workload.starts_with(prefix)));
    assert!(prefixes.iter().any(|prefix| proxy.starts_with(prefix)));
    assert_eq!(
        super::container::project_cleanup_observe_network(project_id),
        crate::types::docker_observe_network_name(project_id, None)
    );
}

#[test]
fn container_name_matching_is_exact_or_anchored() {
    use super::container::{container_name_has_prefix, container_name_is};

    let prefixes = super::container::project_cleanup_container_prefixes("app");
    let service_prefix = prefixes[0].as_str();
    let names = |name: &str| vec![format!("/{name}")];

    // Own services and the managed proxy share the `litebin-<id>.` prefix.
    assert!(container_name_has_prefix(&names("litebin-app.web"), service_prefix));
    assert!(container_name_has_prefix(
        &names(&crate::types::container_name("app", crate::types::DOCKER_PROXY_SERVICE, None)),
        service_prefix
    ));
    // Demo instances and other ids that merely extend this one do not.
    assert!(!container_name_has_prefix(&names("litebin-app-shared.db"), service_prefix));
    assert!(!container_name_has_prefix(&names("litebin-app-2.web"), service_prefix));
    // Session pool numbering: demo-1 must not select demo-10..19.
    assert!(!container_name_has_prefix(&names("litebin-app-demo-10.web"), "litebin-app-demo-1."));

    assert!(container_name_is(&names("litebin-app"), "litebin-app"));
    assert!(!container_name_is(&names("litebin-app-shared"), "litebin-app"));
    assert!(!container_name_is(&names("litebin-app.web"), "litebin-app"));
}

#[test]
fn cleanup_request_keeps_the_project_dir_only_when_asked() {
    use crate::agent_api::CleanupRequest;

    // A caller that predates the field sends none, and means "remove it".
    let old: CleanupRequest = serde_json::from_str(r#"{"project_id":"app","volumes":[]}"#).unwrap();
    assert!(!old.keep_project_dir);
    let reset: CleanupRequest =
        serde_json::from_str(r#"{"project_id":"app","volumes":[],"keep_project_dir":true}"#).unwrap();
    assert!(reset.keep_project_dir);
}

#[test]
fn app_project_network_excludes_observation_and_defaults() {
    use super::image::is_app_project_network;

    assert!(is_app_project_network("litebin-myapp"));
    assert!(!is_app_project_network("litebin-myapp-docker-observe"));
    assert!(!is_app_project_network(crate::types::DEFAULT_DOCKER_NETWORK));
    assert!(!is_app_project_network("bridge"));
    assert!(!is_app_project_network("other-net"));
}

#[test]
fn relative_bind_host_path_uses_projects_dir() {
    use super::image::relative_bind_host_path;

    let path = relative_bind_host_path("projects/myapp/data");
    assert_eq!(path, crate::types::projects_dir().join("myapp").join("data"));
}

#[test]
fn host_network_startup_stabilization_only_applies_to_workload_daemons() {
    use super::container::should_stabilize_startup;

    assert!(should_stabilize_startup(true, false, false));
    assert!(!should_stabilize_startup(false, false, false));
    assert!(!should_stabilize_startup(true, true, false));
    assert!(!should_stabilize_startup(true, false, true));
}

#[test]
fn startup_process_decision_only_fails_confirmed_exits() {
    use super::container::{StartupProcessState, startup_process_state};

    assert_eq!(startup_process_state(Some(false), Some(98)), StartupProcessState::Exited(Some(98)));
    assert_eq!(startup_process_state(Some(false), None), StartupProcessState::Exited(None));
    assert_eq!(startup_process_state(Some(true), Some(1)), StartupProcessState::RunningOrUnknown);
    assert_eq!(startup_process_state(None, None), StartupProcessState::RunningOrUnknown);
}

#[test]
fn startup_log_tail_removes_terminal_controls_and_normalizes_returns() {
    let sanitized = super::container::sanitize_startup_log_chunks([
        "\u{1b}[31merror\u{1b}[0m: address already in use\r",
        "\0listen failed\u{7}\n",
    ]);

    assert_eq!(sanitized, "error: address already in use\nlisten failed");
}

#[test]
fn startup_log_tail_is_bounded_and_keeps_the_end() {
    let prefix = "x".repeat(super::container::STARTUP_LOG_MAX_CHARS);
    let sanitized = super::container::sanitize_startup_log_chunks([prefix.as_str(), "actionable ending"]);

    assert_eq!(sanitized.chars().count(), super::container::STARTUP_LOG_MAX_CHARS);
    assert!(sanitized.ends_with("actionable ending"));
}

#[test]
fn classify_anyhow_without_bollard_as_other() {
    let anyhow_err: anyhow::Error = anyhow::anyhow!("some unrelated error");
    assert_eq!(DockerErrorKind::from_anyhow(&anyhow_err), DockerErrorKind::Other);
}

#[tokio::test]
#[ignore = "requires a local Docker daemon and pulls alpine"]
async fn live_project_networks_never_become_the_gateway() {
    use bollard::models::{ContainerCreateBody, HostConfig, NetworkConnectRequest};
    use bollard::query_parameters::CreateContainerOptions;

    let id = std::process::id();
    // By name alone Docker would prefer the project network.
    let (base, project, name) = (format!("zz-base-{id}"), format!("litebin-aa-{id}"), format!("gw-test-{id}"));
    let docker = DockerManager::new(base.clone(), 128 * 1024 * 1024, 0.25).unwrap();
    docker.pull_image("alpine:3").await.unwrap();
    docker.ensure_named_network(&base).await.unwrap();
    docker.ensure_named_network(&project).await.unwrap();
    let host_config = HostConfig { network_mode: Some(base.clone()), ..Default::default() };
    let config = ContainerCreateBody {
        image: Some("alpine:3".into()),
        cmd: Some(vec!["sleep".into(), "60".into()]),
        host_config: Some(host_config),
        ..Default::default()
    };
    let options = CreateContainerOptions { name: Some(name.clone()), platform: String::new() };
    let raw = &docker.docker;
    raw.create_container(Some(options), config).await.unwrap();
    raw.start_container(&name, None::<bollard::query_parameters::StartContainerOptions>).await.unwrap();
    let priority = async || {
        let networks = raw.inspect_container(&name, None).await.unwrap().network_settings.unwrap().networks.unwrap();
        networks.get(&project).and_then(|endpoint| endpoint.gw_priority)
    };

    docker.connect_container_to_network(&name, &project).await.unwrap();
    let joined = priority().await;
    // As an older version joined it.
    docker.disconnect_container_from_network(&name, &project).await.unwrap();
    let request = NetworkConnectRequest { container: name.clone(), endpoint_config: None };
    raw.connect_network(&project, request).await.unwrap();
    let before = priority().await;
    docker.connect_to_project_networks(&name).await;
    let rejoined = priority().await;

    docker.remove_container(&name).await.unwrap();
    docker.remove_named_network(&project).await.unwrap();
    docker.remove_named_network(&base).await.unwrap();
    assert_eq!((joined, before, rejoined), (Some(-1), Some(0), Some(-1)));
}
