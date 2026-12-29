pub(crate) mod helpers;

mod adopted_volume_tests;
mod auth_tests;
mod backup_tests;
mod cli_tests;
mod dashboard_proxy_tests;
mod deploy_order_tests;
mod deploy_stage_tests;
mod deploy_tokens_tests;
mod device_auth_tests;
mod domain_change_tests;
mod env_tests;
mod volume_delete_tests;
// The folder tests hold a std Mutex across awaits — deliberate: it serializes
// env-var repointing between tests and nothing contends in async context.
#[allow(clippy::await_holding_lock)]
mod export_duplicate_tests;
mod health_tests;
mod image_cleanup_tests;
mod import_preview_tests;
mod janitor_tests;
mod layer_upload_tests;
mod layers_tests;
mod nodes_tests;
mod openapi_auth_tests;
mod orchestrator_path_tests;
mod port_settings_tests;
mod project_backup_tests;
mod projects_tests;
mod registries_tests;
mod remote_project_dir_tests;
mod settings_tests;
mod sleep_settings_tests;
mod stats_offline_tests;
mod token_scope_tests;
mod undo_import_tests;
mod waker_tests;
