> **Status: LiteBin backup enablement implemented; external tool owns backup/restore orchestration. (updated 2026-12-20)**

# Backup enablement: LiteBin APIs + agent runner

LiteBin does not schedule, store, list, or restore backups itself. It exposes the hooks below so an external tool can orchestrate and trigger backups and restore using these APIs as an MVP.

Related: [project-backup.md](project-backup.md) (current status and backup behavior), [backup.md](../topics/backup.md) (platform SQLite backup), [image-layers.md](../topics/image-layers.md) (flat export/import format).

## LiteBin API surface

All project-backup routes are under `/project-backup` and accept session auth or a backup-scoped deploy token:

| Route | Purpose |
|---|---|
| `GET /project-backup/projects` | List projects with backup source descriptors and `runner` capability (`local`, `agent`, or `legacy`) |
| `GET /project-backup/projects/{id}/manifest` | Flat-v4 project manifest (files, volumes, images, flags) for the external tool |
| `GET /project-backup/projects/{id}/images` | Download uploaded `sha256:` images as an OCI-image archive; registry images are skipped |
| `POST /project-backup/nodes/{node_id}/agent-token` | Mint a short-lived, project-scoped backup token on a remote agent and return its Caddy `/__l8b_backup` endpoint + CA cert |
| `POST /project-backup/local/backup` | Run a Rustic backup on the local master node for a project |

Existing project export/import routes are also available to backup-scoped tokens:

- `POST /projects/{id}/export` — flat `.l8b.tar.gz` (optional `age_recipient` for source-side encryption)
- `GET /exports`, `GET /exports/{file}`, `DELETE /exports/{file}` — export artifacts
- `POST /imports`, `GET /imports/{job_id}` — import a flat bundle as a new project

## Agent runner

Agent-side backup endpoints are isolated from normal agent traffic:

- `POST /internal/mint-backup-token` — mTLS-only internal endpoint called by the master; mints an in-memory, project-scoped token with expiry.
- `POST /__l8b_backup/jobs` — start an asynchronous Rustic backup for a scoped project. Requires the backup token header; returns a job ID and status token.
- `GET /__l8b_backup/jobs/{job_id}` — poll job status; requires the job's status token.

Agent backup jobs are in-memory, expire, and are exposed through the agent's Caddy surface. The external tool reaches the agent through the endpoint/CA returned by the master's token-minting route.

## Backup flow

1. The external tool calls `GET /project-backup/projects` and reads the project's manifest via `/manifest`.
2. For a local project it calls `POST /project-backup/local/backup`. For an agent project it calls `/project-backup/nodes/{node_id}/agent-token`, then `POST /__l8b_backup/jobs` on the agent with the minted token.
3. On the project node, the shared Rustic runner:
   - briefly stops the project's containers,
   - copies the full project files and named volumes to a hidden local staging directory,
   - restarts the containers,
   - runs `rustic backup` against the staged copy, encrypting/chunking locally and uploading to the repository configured for the job.
4. If the project has uploaded `sha256:` images, the external tool can download `/project-backup/projects/{id}/images` and store the image layout alongside the project backup.
5. `.env*` is included unless server settings disable env; `.env.l8bin` is always excluded. Registry-referenced images are not backed up.

The local node and agent use the same backup implementation (`litebin-common/src/docker/backup.rs`). Each backup requires the brief container stop and full local copy described above; it is not a live/hot snapshot.

## Restore

LiteBin has no restore UI or in-place restore API. An external tool can restore by supplying a flat manifest-v4 `.l8b.tar.gz` (project, volumes, uploaded images, footer) to a target master's `POST /imports`, which creates a **new project**. Existing-project replacement is not implemented.

Exports accept optional `age_recipient`; LiteBin then encrypts on the master before transfer. The external tool can later transfer/import the flat bundle as needed.

## Capability and security boundary

- Deploy tokens can carry a `backup` capability (`deploy_tokens.backup`); backup-scoped tokens are restricted to backup, export, and import routes.
- `nodes.backup_capable` records that an agent supports the Rustic runner.
- Agent backup tokens and job tokens are short-lived and in-memory; repository credentials are supplied per job by the external tool.
- Rustic is only exercised by the backup APIs above. Normal export/import uses LiteBin's flat-v4 implementation directly and does not use Rustic.

## Code map

- `orchestrator/src/routes/project_backup.rs` — `/project-backup/*` routes.
- `orchestrator/src/auth/guard.rs` — backup-capability route guard.
- `litebin-common/src/agent_api.rs` — backup token/job header and payload types.
- `agent/src/routes/backup.rs` — mTLS token mint, `/__l8b_backup/jobs` handlers, token/job stores.
- `agent/src/routes/waker/caddy.rs` — Caddy exposure for `/__l8b_backup/*`.
- `litebin-common/src/docker/backup.rs` — `RusticBackupSpec` and node-side staging + Rustic backup runner.
- `orchestrator/src/routes/exports.rs`, `imports.rs`, `manage/handlers/export.rs` — flat-v4 export/import and optional age encryption.
