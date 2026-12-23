# Restore Into an Existing Project

> **Status:** Done — LiteBin backend, dashboard restore flow, and backup manager restore-existing flow are implemented.

Restoring a flat-v4 bundle into an existing project replaces the selected data while keeping the target project's ID, owner, node, and status. With configuration selected, it also replaces routes/services/settings/compose from the bundle. It is the missing half of project backup: today `POST /imports` only creates a new project.

## Scope

- **Same-project restore by default** — a bundle from a different project id is rejected unless the request sets `allow_project_mismatch=true` (dashboard shows a confirmation step). When allowed, the bundle's selected data replaces the target's data and volumes are rescoped to the target's volume names.
- **Target identity is preserved** — project ID, owner, node, and status/created timestamps stay untouched.
- **Configuration is selectable** — `include_config=true` restores the bundle's project settings, services, capabilities, volume mappings, routes/custom domain, `compose.yaml`, and `metadata.json`. Conflicting custom domains/aliases are skipped with warnings. The dashboard defaults this to checked.
- **Data is selectable** — project directory, `.env*`, Docker named volume contents, and uploaded `sha256:` images. Absolute host binds remain user-managed and are not touched.
- **Local and agent nodes** — local restores run on the master; agent restores are master-orchestrated (prepare/stop → mint token → stream bundle to the agent → wait → finalize). The dashboard defaults the target node to `local`, filters target projects by that node, and blocks the restore when the bundle's source architecture differs from the node's.
- **Selectable components** — caller chooses `include_files`, `include_env`, `include_volumes`, `include_images`, and `include_config`. API defaults are true/true/true/true/false for version skew; the dashboard checks all restore components by default. At least one component must be selected. `include_env` requires `include_files`.

## Preserved project files

The project directory is replaced. `compose.yaml` and `metadata.json` are restored from the bundle only when `include_config=true`; otherwise the current versions are copied back. Top-level `.env*` follows `include_env`; `.env.l8bin` is never restored from a bundle.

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
  "include_config": true,
  "start_after": true,
  "delete_after_restore": false,
  "allow_project_mismatch": false
}
```

- `file` is an existing bundle in the master's imports folder (uploaded via `POST /imports/upload`).
- Rejects project-id mismatch (unless confirmed), invalid options, and transient project statuses. The master orchestrates the target node: local restore runs locally, agent restore streams directly to the agent.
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
   `POST /__l8b_backup/imports?project_id={id}&old_project_id={manifest_project_id}&replace_existing=true&include_files=...&include_env=...&include_volumes=...&include_images=...&include_config=...&allow_project_mismatch=...`
   - Existing import path is unchanged when `replace_existing` is absent/false.
   - Poll `GET /__l8b_backup/imports/{job_id}` and `DELETE` the completed job as today.
4. `POST /project-backup/projects/{id}/restore/finalize`
   - Body: `{ "image_repoints": [...], "start_after": true, "include_config": true, "manifest": <ExportManifest> }`.
   - With `include_config=true`, `manifest` is required and the master applies the bundle configuration to the existing project ID.
   - Applies repoints, refreshes remote compose metadata, checks capabilities, transitions `stopped`, optionally starts, syncs routes.
5. `POST /project-backup/projects/{id}/restore/fail`
   - Optional body `{ "error": "..." }`; marks the project `error` and logs the failure.

### Agent job additions

`POST /__l8b_backup/imports` query gains optional `replace_existing` (default false), `include_files` (default true), `include_images` (default true), `include_config` (default false), and `allow_project_mismatch` (default false). Existing new-project import behavior is unchanged. Replacing an existing project requires a token minted with `allow_replace`; a bundle from a different project id is rejected unless `allow_project_mismatch=true`.

## Restore engine

New shared module `litebin-common/src/export/restore.rs` used by both the master local restore and the agent restore job:
- `replace_project_directory` — new-tree install; config files are preserved unless `include_config` is true; `.l8b-restore-old-*` backup/rollback.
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
| 1 | LiteBin backend: shared engine, master routes, agent direct restore, dashboard restore mode (local + agent targets), tests | Done |
| 2 | Backup manager restore UI/flow: checkable restore components, same-project restore without target selection, confirmation | Done |
