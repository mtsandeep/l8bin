# Project backup

> **Status: LiteBin backup enablement only (updated 2026-12-20).**
> Backup and restore are **not built into LiteBin** right now. LiteBin exposes narrow hooks so an external tool can orchestrate/trigger backups and restore for projects as an MVP. LiteBin does not assume how that tool schedules, stores, or presents backups and restores.

## What LiteBin provides today

- Backup-scoped deploy tokens (`backup` capability) and `nodes.backup_capable`, so an external tool can authenticate without a full manage token.
- Project backup APIs under `/project-backup/*`:
  - project/source discovery
  - project manifest and uploaded-image archive
  - local-node backup trigger
  - short-lived agent backup token minting
- An agent-side backup runner exposed through `/__l8b_backup/*` with short-lived, project-scoped tokens.
- A shared Rustic backup runner on the project node.
- Flat-v4 project export/import:
  - `POST /projects/{id}/export` produces a self-contained `.l8b.tar.gz` with project files, named volumes, uploaded images, manifest, and footer.
  - Optional `age_recipient` makes the master encrypt the export before it leaves the node.
  - `POST /imports` imports a flat bundle as a new project.

## Current backup behavior

Backups are **full copies taken with project containers briefly stopped**:

1. The local master or agent runner briefly stops the project's containers.
2. It copies the full project files and named volumes to a hidden local staging directory on the node.
3. It restarts the containers.
4. It runs `rustic backup` against the staged copy. Rustic encrypts/chunks and uploads only changed chunks to the repository configured by the external tool.

Notes:
- `.env*` files are included unless the server setting disables env; `.env.l8bin` is always excluded.
- Uploaded `sha256:` images can be captured by the external tool via the project images endpoint; registry-referenced images are skipped.
- Backups are not zero-downtime or filesystem snapshots; containers are stopped for the local staging copy.

## How an external tool uses these hooks

An external tool can discover projects, trigger local or agent backups, read manifests and uploaded images, and restore by importing a flat `.l8b.tar.gz` bundle as a **new project** using LiteBin's import API. Scheduling, storage, retention, and restore presentation are left to that external tool.

## Not in LiteBin today

- Backup and restore are not a LiteBin feature yet; LiteBin only provides the enablement hooks above.
- No built-in restore UI or in-place restore/replace of an existing project.

Restore/replace of an existing project will be handled separately.

## Related

- [agent-backup.md](agent-backup.md) — LiteBin backup APIs, agent runner, and external-tool flow.
- [backup.md](../topics/backup.md) — platform SQLite backup (Litestream), separate from project data.
- [migration.md](migration.md) — flat export/import bundles.
