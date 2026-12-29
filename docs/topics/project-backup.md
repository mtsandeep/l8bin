# Project Backup (Rustic)

LiteBin does not schedule, store, list, or restore project backups itself. It exposes narrow hooks so an external tool can orchestrate and trigger backups of project data — files, named volumes, and uploaded images — and restore them. LiteBin does not assume how that tool schedules, stores, or presents backups and restores.

This covers **project data**. The platform SQLite database (project configs, nodes, routes, settings) is a separate feature: [Backup](backup.md).

## What LiteBin provides

- **Backup-scoped deploy tokens** — a `backup` capability on deploy tokens, so an external tool authenticates without a full manage token.
- **Project backup APIs** under `/project-backup/*` — project/source discovery, a per-project manifest, an uploaded-image archive fallback, a local-node backup trigger, and short-lived agent backup tokens.
- **An agent-side backup runner** exposed through `/__l8b_backup/*` with short-lived, project-scoped tokens.
- **A shared Rustic runner** on whichever node holds the project. The `rustic` and `age` binaries ship in the LiteBin runtime image.
- **Flat export/import** — `POST /projects/{id}/export` produces a self-contained `.l8b.tar.gz`; `POST /imports` brings it back as a new project, and `POST /project-backup/projects/{id}/restore` restores selected data into an existing project. Exports accept an optional `age_recipient` so the master encrypts the archive before it leaves the node.

## How a backup runs

Backups are **full copies taken with the project's containers briefly stopped** — not live snapshots:

1. The runner on the project's node (local master or agent) briefly stops the project's containers.
2. It copies the full project files and named volumes to a hidden local staging directory.
3. It restarts the containers.
4. It runs `rustic backup` against the staged copy. Rustic encrypts, chunks, and uploads only changed chunks to the repository supplied for that job.

The staging directory (`.l8b-backup-stage-*` inside the node's projects folder) and the helper containers are removed when the job finishes. Free disk space is checked before anything is stopped — staging needs the data size plus a buffer (at least 256 MB) — so a full disk fails the job up front rather than mid-copy.

Notes:

- `.env*` files are included unless the request sets `include_env: false`; `.env.l8bin` (LiteBin's snapshot file) is always excluded.
- Uploaded `sha256:` images are captured locally on the project's node and backed up into the same repository as a companion `/images` snapshot. Registry-referenced images are never backed up — they are re-pulled. Captures land in a persistent per-node cache (`.l8b-image-cache/<project>` under the projects dir): images already in the cache skip the docker export entirely, so repeat backups with unchanged images run the image phase in seconds. Each entry is integrity-checked against its OCI manifest before reuse, and the cache is safe to delete at any time — the next backup re-captures what it needs.
- Repository, password, tags, and whether to initialize the repository are supplied per job by the calling tool. LiteBin stores none of them.
- There is no scheduler. Each backup is a single on-demand job.

### Image backup disk space and preflight

Uploaded images are **streamed directly** from `docker export` into `.l8b-image-cache/<project>/blobs/sha256/` in a single forward pass — no full temporary `save_tar` file is written to disk. Existing `blobs/sha256/<hex>` layers are skipped without rewriting, so peak extra disk usage during backup is **at most ~1×** the new image data (and **0** for unchanged cache hits).

Before exporting pending (cache-miss) images, preflight checks free space on the cache filesystem:

```text
required = max(0, sum(pending_image_inspect_sizes) - reclaimable_project_cache) + 256 MiB
```

- **Why `1×` instead of a smaller factor (e.g. `0.5×` or `0.7×`):** `docker inspect`'s `.Size` always reports the **uncompressed** size. On **classic `overlay2`** (Docker Engine 28 and earlier), `docker export` outputs uncompressed layer tars (~`1.0×` of `info.size`). On **Docker Engine 29+ with the containerd image store** (`io.containerd.snapshotter.v1`), pulled/compressed layers are exported compressed (often `0.3×–0.5×` of `info.size`), *but* uncompressed local uploads or incompressible layers (weights, media, binaries) can still be `~1.0×`. Keeping `1×` avoids fragile driver-specific heuristics and guarantees safe headroom on every host.
- **Why only `reclaimable_project_cache` is subtracted:** On a rebuilt image, old blobs remain in `.l8b-image-cache/<project>/` until `prune_image_cache` runs after capture (so shared base layers can be reused first). Preflight credits back **only** blobs in that same project's cache that are not referenced by kept cache-hit images — never another project's cache or images that must stay cached.
- **Live safety floor during streaming:** While writing blobs, LiteBin checks available disk space every 16 MiB. If free space drops below **256 MiB**, the stream aborts cleanly and removes `.tmp-*` and any newly created blobs from that failed image so Docker and running apps are never starved of disk.
- **Checking real export size vs `info.size`:** You can inspect your node's Docker driver with `docker info --format '{{.Driver}} | {{.DriverStatus}}'` and measure an image's actual exported size (without writing to disk) with `docker save <image_id> | wc -c`.

**Planned enhancement (`skip_space_preflight`):** For tight containerd nodes where a user knows the compressed export fits even though `free < 1× sum(inspect.Size)`, a future opt-in `skip_space_preflight: bool` flag (default `false`) will bypass only the upfront `df -Pk` check and log a warning — **always keeping the 256 MiB live free-space floor active** during streaming.

## Master API

All `/project-backup/*` routes accept a dashboard session or a backup-scoped deploy token.

| Route | Purpose |
|---|---|
| `GET /project-backup/projects` | Projects with backup source descriptors and the node's runner capability (`local`, `agent`, or `legacy`) |
| `GET /project-backup/nodes` | Non-decommissioned nodes with status and architecture — for choosing backup and import targets |
| `GET /project-backup/projects/{id}/manifest` | Flat-v4 project manifest (files, volumes, images, flags) for the external tool |
| `GET /project-backup/projects/{id}/images` | Legacy uploaded-image archive fallback; registry images are skipped |
| `POST /project-backup/nodes/{node_id}/agent-token` | Mint a short-lived, project-scoped backup token on a remote agent; returns the agent's `/__l8b_backup` endpoint and CA certificate |
| `POST /project-backup/local/backup` | Run a Rustic backup for a project on the local master node; accepts optional `image_refs` and returns the project snapshot plus optional `images_snapshot_id`/`captured_images` |
| `POST /project-backup/projects/{id}/restore` | Restore a bundle from the imports folder into an existing project on its current node |
| `GET /project-backup/projects/{id}/restore/status` | Report whether the latest restore is `restoring`, `completed`, `failed`, or `unknown` |
| `POST /project-backup/projects/{id}/restore/prepare` | Validate and stop an existing agent project for direct restore |
| `POST /project-backup/projects/{id}/restore/agent-token` | Mint an import token that may replace the existing agent project |
| `POST /project-backup/projects/{id}/restore/finalize` | Apply image repoints and optionally start an existing-project restore |
| `POST /project-backup/projects/{id}/restore/fail` | Mark an existing-project restore failed |

The export and import routes are also open to backup-scoped tokens:

- `POST /projects/{id}/export` — flat `.l8b.tar.gz` (optional `age_recipient`); `GET /exports/jobs/{id}` polls the job
- `GET /exports/{file}`, `DELETE /exports/{file}` — download or remove one export artifact
- `POST /imports`, `POST /imports/upload` — import a flat bundle as a new project

## Agent runner

Agent-side backup endpoints are isolated from normal agent traffic:

- `POST /internal/mint-backup-token` — mTLS-only; called by the master. Mints an in-memory, project-scoped token that expires.
- `POST /__l8b_backup/jobs` — starts an asynchronous Rustic backup for a scoped project. Accepts optional `image_refs`; requires the backup token header; returns a job id and a status token.
- `GET /__l8b_backup/jobs/{job_id}` — polls job state, including optional `images_snapshot_id` and captured image metadata; requires that job's status token.
- `POST /__l8b_backup/exports` — starts a full flat-v4 export job for a scoped project from a caller-supplied project manifest; requires the backup token header.
- `GET /__l8b_backup/exports/{job_id}` — polls the export job; `GET …/archive` streams the packed `.l8b.tar.gz`; both require the job status token.
- `DELETE /__l8b_backup/exports/{job_id}` — removes the job and its staged files.
- `POST /__l8b_backup/imports` — streams a flat-v4 bundle for an import-scoped project and starts a restore job; requires an import-scoped token. With `replace_existing=true`, requires a restore token and replaces the existing project's selected data.
- `GET /__l8b_backup/imports/{job_id}` — polls the import job, including image-ref repoints; `DELETE …` drops the completed job; both require the job status token.
- `POST /__l8b_backup/imports/stage` — streams a replace bundle into agent-local staging without touching the project; requires an upload-only stage token.
- `GET /__l8b_backup/imports/stage/{job_id}` — staged state plus bundle/manifest hashes; `POST …/apply` (restore-scoped token) applies the staged bundle; `DELETE …` discards it. All require the job status token except apply, which uses the restore token.

Agent jobs live in memory and expire. Import tokens are minted with `allow_import` and are rejected by backup/export endpoints (and vice versa). The external tool reaches the agent through the endpoint and CA returned by the master; the `/__l8b_backup/*` paths are served through the agent's Caddy.

## Backup flow

1. The tool lists projects (`GET /project-backup/projects`) and reads the target's manifest (`/manifest`).
2. For a **local** project it calls `POST /project-backup/local/backup`. For an **agent** project it mints a token (`/project-backup/nodes/{node_id}/agent-token`), then calls `POST /__l8b_backup/jobs` on the agent with it and polls the job.
3. On the project's node, the shared runner stages and backs up as described above.
4. If the project has uploaded `sha256:` images, the tool passes those refs as `image_refs` with the backup request. The node captures the images locally and creates a companion Rustic snapshot at `/images`, tagged `litebin:images-for=<project-snapshot-id>`, in the same repository. The response returns `images_snapshot_id` and per-image `manifest_digest`/`layers` metadata. Older nodes ignore `image_refs`; the legacy `/project-backup/projects/{id}/images` archive remains available for that case.
5. For a full flat-v4 archive on an agent node, the tool can fetch `/project-backup/projects/{id}/manifest` from the master, mint an agent token, and post the manifest to the agent's `/__l8b_backup/exports`. The agent stages and packs the archive locally; the tool downloads it from `/__l8b_backup/exports/{job_id}/archive` and deletes the job afterward. Local-node projects use `POST /projects/{id}/export` as before.

## Restore

The dashboard's Transfer page can import a bundle as a new project or restore selected data into an existing project on its current node (local or agent). An external tool restores through the same APIs by supplying a flat manifest-v4 `.l8b.tar.gz` either as a **new** project or into an **existing** project.

### New project

- For a **local** target, upload to `POST /imports/upload` and call `POST /imports`.
- For an **agent** target, the master first creates/validates the pending project from the manifest at `POST /project-backup/imports/prepare`, then mints an import-scoped agent token at `POST /project-backup/imports/{project_id}/agent-token`. The tool streams the bundle directly to the agent's `POST /__l8b_backup/imports`, polls the agent job, and calls `POST /project-backup/imports/{project_id}/finalize` on the master with the job's image-ref repoints. Failures are recorded through `POST /project-backup/imports/{project_id}/fail`. Older agents/masters fall back to the master `/imports` flow.

### Existing project

Restoring into an existing project keeps its ID, owner, and lifecycle metadata; it replaces the selected data and optionally the bundle's configuration on the project's current node (local or agent). The manifest records the source node as provenance, but the restore target is chosen independently; the dashboard defaults to the local node and target projects are filtered by node. When both source and target architectures are known, they must match. Same-project bundles are restored directly; a bundle from a different project id requires explicit `allow_project_mismatch=true` confirmation (dashboard prompts before restoring). When allowed, volume names are rescoped to the target project's names.

- `include_files` (default true) — replace the project directory. Live config files `compose.yaml` and `metadata.json` stay current unless `include_config` is true.
- `include_env` (default true) — replace top-level `.env*` from the bundle; requires `include_files`. With `include_env=false`, the current `.env*` is preserved. `.env.l8bin` is never restored.
- `include_volumes` (default true) — replace Docker named volume contents from the bundle.
- `include_images` (default true) — load uploaded `sha256:` images and repoint the project's image refs.
- `include_config` (default false in the API; checked by default in the dashboard) — restore `compose.yaml`/`metadata.json` and manifest-backed configuration: project settings, services, capabilities, volume mappings, path routes, custom domain, and alias subdomains. The target project id is preserved; conflicting custom domains/aliases are skipped with warnings.

At least one component must be selected. The project is stopped before changes and reported as `importing`; restore is offline.

Example request body for `POST /project-backup/projects/{id}/restore`:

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

**Local project:** upload the bundle to `POST /imports/upload`, then call `POST /project-backup/projects/{id}/restore`. The route validates the request, clears prior deploy logs, sets status `importing`, and returns `202 { "project_id", "status": "restoring", "warnings" }` immediately; the background job stops the project and clears its Caddy route before restoring. Poll `GET /project-backup/projects/{id}/restore/status` for `state` (`restoring`, `completed`, `failed`, or `unknown`), the current `project_status`, and `error` when failed.

**Agent project:**

1. `POST /project-backup/projects/{id}/restore/prepare` with the manifest and component flags validates the request, stops the project, and returns the target node.
2. `POST /project-backup/projects/{id}/restore/agent-token` mints an import token with `allow_replace`; if the agent does not support in-place restore the project returns to `stopped` and the route returns `501`.
3. Stream the bundle to the agent's `POST /__l8b_backup/imports` with `replace_existing=true` and the component flags; poll `GET /__l8b_backup/imports/{job_id}` and delete the completed job.
4. `POST /project-backup/projects/{id}/restore/finalize` applies configuration (when requested), image repoints, refreshes `compose.yaml` and `.env` on the master when configuration was restored, and optionally starts the project.
5. `POST /project-backup/projects/{id}/restore/fail` records failure and marks the project `error`.

### Staged restore (agent projects)

For large bundles the caller can keep the master out of the transfer path: the bytes go straight from the caller to the agent while the project keeps running, and the master only coordinates and applies.

1. `POST /project-backup/projects/{id}/restore-sessions` — send the parsed manifest, its raw-bytes `manifest_sha256`, the bundle `bundle_sha256`/`bundle_size`, include flags, and `start_after`:

   ```json
   {
     "mode": "replace_existing",
     "manifest": { "...": "manifest-v4 object" },
     "manifest_sha256": "…",
     "bundle_sha256": "…",
     "bundle_size": 10737418240,
     "include_files": true,
     "include_env": true,
     "include_volumes": true,
     "include_images": true,
     "include_config": false,
     "start_after": true,
     "allow_project_mismatch": false
   }
   ```

   The master validates the manifest and options, rejects a project with an active session, stores the session, and returns `session_id`, `state`, `project_status`, `warnings`, and `upload` credentials (`token`, `endpoint`, `ca_cert_pem`, `expires_at`, `allow_stage`). The project is **not** stopped here.
2. Upload the bundle to the agent's `POST /__l8b_backup/imports/stage` (query: `project_id`, `old_project_id`, `session_id`, include flags, `bundle_size`; header: the stage token). The agent streams the body into `.l8b-staging-*` outside the project directory, hashes the bundle and the archive's raw `manifest.json`, checks free space, and returns `job_id`/`status_token` plus the computed hashes. A disconnect deletes the partial staging files.
3. `POST /project-backup/restore-sessions/{session_id}/upload-complete` with the agent `stage_job_id`/`stage_status_token`, `bundle_sha256`, and `size_bytes`. The master verifies the staged job's session/project binding, manifest hash, bundle hash, and size; on mismatch the session fails and the staged files are deleted with the project untouched. On success it stops the project, mints an `allow_replace` apply token, and asks the agent to apply.
4. `GET /project-backup/restore-sessions/{session_id}` — states `staging → stopping → applying → finalizing → completed`, or `failed`/`cancelled`; the response includes `project_status`, `warnings`, `error`, and `expires_at`. The master deletes the staged files and finalizes image repoints when the apply completes.
5. `DELETE /project-backup/restore-sessions/{session_id}` — cancels an unapplied session and removes the staged bundle. Rejected once stopping/apply has started.

While a session is active (through `finalizing`) the project is locked: stop/start/restart, delete, recreate/redeploy, duplicate, migrate, export, import, other restores, and settings/env/compose changes are rejected; status, stats, logs, and public traffic still work. Sessions default to a 24-hour TTL (requests may shorten, never extend); expired sessions fail and their staged files are deleted.

**Failure policy:** failures before the apply (session creation, upload, verification) never stop or modify the project. If the agent apply fails with a successful file/volume rollback, the previous project is restarted and the project is **not** marked `error` — the reason lands in the restore logs. If rollback itself fails, the project is marked `error`. If apply succeeded but master finalize fails, the project stays stopped for the operator to inspect. Masters/agents without staged support return `404`/`501`; callers should `DELETE` the session before falling back to the master-relay flow above so the project lock releases.

**Rollback:** the current project directory is renamed to a temporary `.l8b-restore-old-*` directory and restored on failure. Docker volumes cannot be renamed, so each existing target volume is copied to a temporary backup volume first; the restored data replaces the original volume name and the backup is copied back if replacement fails. Backups are deleted after success. A failed volume rollback leaves the backup volume in place and names it in the error.

LiteBin does not read Rustic repositories. `POST /imports` accepts a flat bundle only, so producing that bundle from a stored snapshot is left to the external tool. Exports can be encrypted with `age_recipient` before they leave the master; the tool decrypts them when needed.

## Security boundary

- Deploy tokens carry a cumulative scope; `backup` is a dedicated capability that reaches only the backup, export, import, and restore routes.
- `nodes.backup_capable` records that a node supports the Rustic runner. It is set when a backup on that node succeeds.
- `GET /imports` reads only the first tar entry (`manifest.json`) to return each bundle's `project_id`/`project_name`; payload data is not extracted or scanned, and a bundle whose first entry is not the manifest is rejected.
- Agent backup tokens, import tokens, and job status tokens are short-lived and held in memory only. Direct agent calls use HTTPS to the agent endpoint with the platform CA returned by the master; import tokens are project-scoped and cannot call backup/export endpoints. Replacing an existing project requires a token minted with `allow_replace`, which is only issued after the project is prepared and stopped.
- Repository credentials are supplied per job and never persisted by LiteBin.
- Rustic is exercised only by the backup APIs above. Normal export/import uses LiteBin's flat-v4 implementation directly and does not use Rustic.

## Implementation

| Piece | Location |
|---|---|
| `/project-backup/*` routes | `orchestrator/src/routes/project_backup/` |
| Backup-capability route guard | `orchestrator/src/auth/guard.rs` |
| Token and job header/payload types | `litebin-common/src/agent_api.rs` |
| mTLS token mint, `/__l8b_backup/jobs`, `/__l8b_backup/exports`, token and job stores | `agent/src/routes/backup.rs`, `agent/src/routes/export.rs` |
| `/__l8b_backup/imports` and agent-local restore | `agent/src/routes/import.rs` |
| Direct import prepare/token/finalize/fail master routes | `orchestrator/src/routes/project_backup/direct_import.rs` |
| Staged restore sessions (master) and staged endpoints (agent) | `orchestrator/src/routes/project_backup/staged_restore.rs`, `agent/src/routes/import.rs` |
| Existing-project restore master routes | `orchestrator/src/routes/project_backup/restore.rs` |
| Shared export bundle primitives (`manifest`, `tree`, `bundle`, `restore`, staging) | `litebin-common/src/export/` |
| In-place restore engine (directory swap, volume backup/rollback, images) | `litebin-common/src/export/restore.rs` |
| Caddy exposure for `/__l8b_backup/*` | `agent/src/routes/waker/caddy.rs` |
| `RusticBackupSpec`, `RusticBackupImagesSpec`, staging, and the Rustic runner | `litebin-common/src/docker/backup/` |
| Flat-v4 export/import and age encryption | `orchestrator/src/routes/exports.rs`, `imports.rs`, `manage/handlers/export.rs` |

The runner detects its helper image from the running platform container; `LITEBIN_BACKUP_HELPER_IMAGE` overrides it.

## Related

- [Backup](backup.md) — platform SQLite backup (Litestream). Separate from project data.
- [Multi-server](multi-server.md) — moving projects between masters with export/import bundles.
- [Image layers](image-layers.md) — how uploaded images are captured in bundles.
