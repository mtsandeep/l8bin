-- Master-side staged restore sessions for agent-node replaces.
CREATE TABLE IF NOT EXISTS restore_staging_sessions (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    state TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    manifest_sha256 TEXT NOT NULL,
    options_json TEXT NOT NULL,
    include_config INTEGER NOT NULL DEFAULT 0,
    start_after INTEGER NOT NULL DEFAULT 1,
    allow_project_mismatch INTEGER NOT NULL DEFAULT 0,
    expected_bundle_sha256 TEXT NOT NULL,
    expected_size_bytes INTEGER NOT NULL,
    stage_job_id TEXT,
    stage_status_token TEXT,
    apply_job_id TEXT,
    apply_status_token TEXT,
    was_running INTEGER NOT NULL DEFAULT 0,
    warnings_json TEXT NOT NULL DEFAULT '[]',
    error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_restore_staging_sessions_project
    ON restore_staging_sessions (project_id, state);
CREATE INDEX IF NOT EXISTS idx_restore_staging_sessions_expiry
    ON restore_staging_sessions (expires_at);
