# Restore Into an Existing Project

> **Status:** In progress — Phase 1 (LiteBin backend) being implemented; Phase 2 (backup manager UI/flow) not started.

Restoring a flat-v4 bundle into an existing project replaces selected project data while keeping the project's identity and configuration. It is the missing half of project backup: today `POST /imports` only creates a new project.

## Scope

- **Same-project restore only** — the bundle's `manifest.project.id` must match the target project id. Restoring a different project's bundle into an existing project is rejected.
- **Keep project identity and config** — project ID, routes/domains, services, ports, capabilities, and DB settings stay untouched.
- **Replace only data** — selected parts of the project directory, Docker named volume contents, and uploaded `sha256:` images. Absolute host binds remain user-managed and are not touched.
- **Local and agent nodes** — local projects run the restore on the master; agent projects stream the bundle directly to the agent.
- **Selectable components** — caller chooses `include_files`, `include_env`, `include_volumes`, and `include_images`; all default to true. At least one component must be selected. `include_env` requires `include_files`.

## Preserved project files

The project directory is replaced except for live configuration files copied back from the current directory:

- `compose.yaml` — current deployment config stays authoritative.
- `metadata.json` — current container metadata stays authoritative.
- Top-level `.env*` when `include_env=false`; `.env.l8bin` is never restored from a bundle.

All other project files (including relative bind data under `projects/<id>/...`) come from the bundle. When `include_files=false`, the project directory is untouched.

## Safety and rollback

Restore is offline: the project's containers stop before data changes and the project status becomes `importing` until finalize settles it.

- **Project directory** — renames the current directory to `.l8b-restore-old-<job>` before installing the restored tree; renames it back on failure; deletes it on success.
- **Named Docker volumes** — Docker cannot rename volumes, so each existing target volume is copied to a temporary backup volume before it is removed. The restored data is imported into the original volume name. On success backups are deleted; on failure the restored volume is removed and the backup is copied back. A failed rollback leaves the backup volume in place and reports its name.
- **Uploaded images** — loaded after files and volumes; image ref repoints are returned to the master and applied to the existing project.
- **Failure** — data rollback runs inside the node restore engine; the master marks the project `error` after recording the failure. The project stays stopped.
- **Start** — after a successful restore the project transitions to `stopped`; when `start_after` is true the master starts it with the normal start path.

## API

All master `/project-backup/*` routes accept a dashboard session or a backup-scoped deploy token. Restore routes require project ownership.

### Local project — `POST /project-backup/projects/{id}/restore`

Request:

```json
{
  "file": "bundle.l8b.tar.gz",
  "include_files": true,
  "include_env": true,
  "include_volumes": true,
  "include_images": true,
  "start_after": true,
  "delete_after_restore": false
}
```

- `file` is an existing bundle in the master's imports folder (uploaded via `POST /imports/upload`).
- Rejects non-local projects, bundle project-id mismatch, invalid options, and transient project statuses.
- Stops the project synchronously, sets `importing`, removes its Caddy route, and runs the restore in the background.
- Returns `202 { "project_id", "status": "restoring", "warnings" }`.

### Agent project — direct restore

1. `POST /project-backup/projects/{id}/restore/prepare`
   - Body: `{ "manifest": <ExportManifest>, <RestoreOptions> }`.
   - Validates the manifest/project/node/architecture and options, stops the project synchronously, sets `importing`, removes its Caddy route.
   - Returns `{ "project_id", "old_project_id", "target_node_id", "warnings" }`.
2. `POST /project-backup/projects/{id}/restore/agent-token`
   - Mints an import-scoped agent token for the existing project. If the agent does not confirm `allow_import`, marks the project `stopped` and returns `501` (no legacy in-place fallback).
3. Stream the `.l8b.tar.gz` to the agent:
   `POST /__l8b_backup/imports?project_id={id}&old_project_id={id}&replace_existing=true&include_files=...&include_env=...&include_volumes=...&include_images=...`
   - Existing import path is unchanged when `replace_existing` is absent/false.
   - Poll `GET /__l8b_backup/imports/{job_id}` and `DELETE` the completed job as today.
4. `POST /project-backup/projects/{id}/restore/finalize`
   - Body: `{ "image_repoints": [...], "start_after": true }`.
   - Applies repoints, refreshes remote compose metadata, checks capabilities, transitions `stopped`, optionally starts, syncs routes.
5. `POST /project-backup/projects/{id}/restore/fail`
   - Optional body `{ "error": "..." }`; marks the project `error` and logs the failure.

### Agent job additions

`POST /__l8b_backup/imports` query gains optional `replace_existing`, `include_files`, `include_images` (all default false/true/false compatible: defaults `replace_existing=false`, `include_files=true`, `include_images=true`). Existing new-project import behavior is unchanged.

## Restore engine

New shared module `litebin-common/src/export/restore.rs` used by both the master local restore and the agent restore job:

- `replace_project_directory` — new-tree install with preserved config files and `.l8b-restore-old-*` backup/rollback.
- `DockerManager` helpers — `volume_exists`, `copy_volume` for backup/rollback.
- `restore_existing_project` — preflights bundle payloads, swaps files, backs up/replaces/rolls back named volumes, loads included images, deletes backups on success, and returns `Vec<ImageRefRepoint>`.

## Verification

- Unit tests in `litebin-common/src/export/restore.rs` cover directory swap, config preservation, env filtering, `.env.l8bin` exclusion, and rollback.
- Route/openapi/auth tests cover the new master routes and agent import validation.
- `cargo fmt --all -- --check`, workspace `clippy -- -D warnings`, and common/agent/orchestrator tests must pass.

## Files

| Area | Files |
|---|---|
| Shared restore engine | `litebin-common/src/export/restore.rs`, `litebin-common/src/export/mod.rs` |
| Docker volume helpers | `litebin-common/src/docker/transfer.rs` |
| Master restore routes | `orchestrator/src/routes/project_backup.rs`, `orchestrator/src/app.rs`, `orchestrator/src/openapi.rs`, `orchestrator/src/tests/helpers.rs` |
| Local restore job | `orchestrator/src/routes/project_backup.rs` |
| Agent restore job | `agent/src/routes/import.rs` |
| Docs | `docs/topics/project-backup.md`, `docs/planning/roadmap.md`, `docs/planning/disaster-recovery.md`, `CHANGELOG.md` |

## Order

| Phase | Scope | Status |
|---|---|---|
| 1 | LiteBin backend: shared engine, master routes, agent direct restore, tests | Implementing |
| 2 | Backup manager restore UI/flow: checkable restore components, existing-project target selection, confirmation | Not started |
