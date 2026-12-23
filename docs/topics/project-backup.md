# Project Backup (Rustic)

LiteBin does not schedule, store, list, or restore project backups itself. It exposes narrow hooks so an external tool can orchestrate and trigger backups of project data — files, named volumes, and uploaded images — and restore them. LiteBin does not assume how that tool schedules, stores, or presents backups and restores.

This covers **project data**. The platform SQLite database (project configs, nodes, routes, settings) is a separate feature: [Backup](backup.md).

## What LiteBin provides

- **Backup-scoped deploy tokens** — a `backup` capability on deploy tokens, so an external tool authenticates without a full manage token.
- **Project backup APIs** under `/project-backup/*` — project/source discovery, a per-project manifest, an uploaded-image archive fallback, a local-node backup trigger, and short-lived agent backup tokens.
- **An agent-side backup runner** exposed through `/__l8b_backup/*` with short-lived, project-scoped tokens.
- **A shared Rustic runner** on whichever node holds the project. The `rustic` and `age` binaries ship in the LiteBin runtime image.
- **Flat export/import** — `POST /projects/{id}/export` produces a self-contained `.l8b.tar.gz`; `POST /imports` brings it back as a new project. Exports accept an optional `age_recipient` so the master encrypts the archive before it leaves the node.

## How a backup runs

Backups are **full copies taken with the project's containers briefly stopped** — not live snapshots:

1. The runner on the project's node (local master or agent) briefly stops the project's containers.
2. It copies the full project files and named volumes to a hidden local staging directory.
3. It restarts the containers.
4. It runs `rustic backup` against the staged copy. Rustic encrypts, chunks, and uploads only changed chunks to the repository supplied for that job.

The staging directory (`.l8b-backup-stage-*` inside the node's projects folder) and the helper containers are removed when the job finishes. Free disk space is checked before anything is stopped — staging needs the data size plus a buffer (at least 256 MB) — so a full disk fails the job up front rather than mid-copy.

Notes:

- `.env*` files are included unless the request sets `include_env: false`; `.env.l8bin` (LiteBin's snapshot file) is always excluded.
- Uploaded `sha256:` images are captured locally on the project's node and backed up into the same repository as a companion `/images` snapshot. Registry-referenced images are never backed up — they are re-pulled.
- Repository, password, tags, and whether to initialize the repository are supplied per job by the calling tool. LiteBin stores none of them.
- There is no scheduler. Each backup is a single on-demand job.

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
- `POST /__l8b_backup/imports` — streams a flat-v4 bundle for an import-scoped project and starts a restore job; requires an import-scoped token.
- `GET /__l8b_backup/imports/{job_id}` — polls the import job, including image-ref repoints; `DELETE …` drops the completed job; both require the job status token.

Agent jobs live in memory and expire. Import tokens are minted with `allow_import` and are rejected by backup/export endpoints (and vice versa). The external tool reaches the agent through the endpoint and CA returned by the master; the `/__l8b_backup/*` paths are served through the agent's Caddy.

## Backup flow

1. The tool lists projects (`GET /project-backup/projects`) and reads the target's manifest (`/manifest`).
2. For a **local** project it calls `POST /project-backup/local/backup`. For an **agent** project it mints a token (`/project-backup/nodes/{node_id}/agent-token`), then calls `POST /__l8b_backup/jobs` on the agent with it and polls the job.
3. On the project's node, the shared runner stages and backs up as described above.
4. If the project has uploaded `sha256:` images, the tool passes those refs as `image_refs` with the backup request. The node captures the images locally and creates a companion Rustic snapshot at `/images`, tagged `litebin:images-for=<project-snapshot-id>`, in the same repository. The response returns `images_snapshot_id` and per-image `manifest_digest`/`layers` metadata. Older nodes ignore `image_refs`; the legacy `/project-backup/projects/{id}/images` archive remains available for that case.
5. For a full flat-v4 archive on an agent node, the tool can fetch `/project-backup/projects/{id}/manifest` from the master, mint an agent token, and post the manifest to the agent's `/__l8b_backup/exports`. The agent stages and packs the archive locally; the tool downloads it from `/__l8b_backup/exports/{job_id}/archive` and deletes the job afterward. Local-node projects use `POST /projects/{id}/export` as before.

## Restore

LiteBin has no restore UI and no in-place restore API. An external tool restores by supplying a flat manifest-v4 `.l8b.tar.gz` as a **new** project:

- For a **local** target, upload to `POST /imports/upload` and call `POST /imports`.
- For an **agent** target, the master first creates/validates the pending project from the manifest at `POST /project-backup/imports/prepare`, then mints an import-scoped agent token at `POST /project-backup/imports/{project_id}/agent-token`. The tool streams the bundle directly to the agent's `POST /__l8b_backup/imports`, polls the agent job, and calls `POST /project-backup/imports/{project_id}/finalize` on the master with the job's image-ref repoints. Failures are recorded through `POST /project-backup/imports/{project_id}/fail`. Older agents/masters fall back to the master `/imports` flow.

Replacing an existing project's data from a backup is not implemented.

LiteBin does not read Rustic repositories. `POST /imports` accepts a flat bundle only, so producing that bundle from a stored snapshot is left to the external tool. Exports can be encrypted with `age_recipient` before they leave the master; the tool decrypts them when needed.

## Security boundary

- Deploy tokens carry a cumulative scope; `backup` is a dedicated capability that reaches only the backup, export, and import routes.
- `nodes.backup_capable` records that a node supports the Rustic runner. It is set when a backup on that node succeeds.
- Agent backup tokens, import tokens, and job status tokens are short-lived and held in memory only. Direct agent calls use HTTPS to the agent endpoint with the platform CA returned by the master; import tokens are project-scoped and cannot call backup/export endpoints.
- Repository credentials are supplied per job and never persisted by LiteBin.
- Rustic is exercised only by the backup APIs above. Normal export/import uses LiteBin's flat-v4 implementation directly and does not use Rustic.

## Implementation

| Piece | Location |
|---|---|
| `/project-backup/*` routes | `orchestrator/src/routes/project_backup.rs` |
| Backup-capability route guard | `orchestrator/src/auth/guard.rs` |
| Token and job header/payload types | `litebin-common/src/agent_api.rs` |
| mTLS token mint, `/__l8b_backup/jobs`, `/__l8b_backup/exports`, token and job stores | `agent/src/routes/backup.rs`, `agent/src/routes/export.rs` |
| `/__l8b_backup/imports` and agent-local restore | `agent/src/routes/import.rs` |
| Direct import prepare/token/finalize/fail master routes | `orchestrator/src/routes/project_backup.rs` |
| Shared export bundle primitives (`manifest`, `tree`, `bundle`, staging) | `litebin-common/src/export/` |
| Caddy exposure for `/__l8b_backup/*` | `agent/src/routes/waker/caddy.rs` |
| `RusticBackupSpec`, `RusticBackupImagesSpec`, staging, and the Rustic runner | `litebin-common/src/docker/backup.rs` |
| Flat-v4 export/import and age encryption | `orchestrator/src/routes/exports.rs`, `imports.rs`, `manage/handlers/export.rs` |

The runner detects its helper image from the running platform container; `LITEBIN_BACKUP_HELPER_IMAGE` overrides it.

## Related

- [Backup](backup.md) — platform SQLite backup (Litestream). Separate from project data.
- [Multi-server](multi-server.md) — moving projects between masters with export/import bundles.
- [Image layers](image-layers.md) — how uploaded images are captured in bundles.
