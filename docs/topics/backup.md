# Platform Backup (SQLite)

LiteBin's platform data — the SQLite database containing all project configs, node configs, routes, and settings — is backed up via [Litestream](https://litestream.io/).

Backup is opt-in from the dashboard (Settings → Backup) or CLI — nothing is installed until enabled. LiteBin generates the litestream config and manages the sidecar container; the data model (single replica, daily local copies, manual snapshots) is LiteBin's own.

## How It Works

```
┌─────────────────────────────┐      ┌──────────────────────────────┐
│  litebin-orchestrator       │      │  litebin-backup (sidecar)    │
│                             │      │                              │
│  /app/data/litebin.db  ◄────┼──────┼─  /data/litebin.db (ro use)  │
│  /app/data/litestream.yml ──┼─────►│  /data/litestream.yml (cfg)  │
│                             │      │         │ WAL streaming      │
│  owns config, manages       │      │         ▼                    │
│  container via Docker API   │      │  file:///data/backups/...    │
│                             │      │  (no S3: local replica)      │
│  daily task (S3 mode):      │      │  s3://bucket/prefix          │
│  litestream restore →       │◄─────┼─ (S3 configured: the replica)│
│  /data/backups/daily/       │      │                              │
└─────────────────────────────┘      └──────────────────────────────┘
          both mount the same `orchestrator-data` volume
```

- **Opt-in from the dashboard.** Nothing is installed by default. "Enable backup" pulls `litestream/litestream:0.5.17`, creates the sidecar container via the Docker API (same mechanism as project containers), and starts streaming. Disabling stops and removes the container; replicas stay on the volume and resume on re-enable.
- **The orchestrator owns `litestream.yml`** (at `/app/data/litestream.yml`, shared via the volume). Generated from DB `settings` rows at boot and on every config change. The DB is the single source of truth — `install.sh` never writes it, and updates never clobber user config.
- **One replica per database** (litestream ≥0.5 constraint): without R2/S3 the sidecar streams to the local file replica (30-day retention); once an R2/S3 destination is configured, the sidecar streams there instead (continuous, point-in-time restore).
- **In R2/S3 mode the local copy is a daily snapshot** taken by the orchestrator (`litestream restore` into `/data/backups/daily/litebin-YYYY-MM-DD.db`, 30 retained) — the bypass restore option, and daily proof the destination is restorable. A failed snapshot retries every 10 minutes and surfaces as a stale local-daily in the status.
- **Destination health**: sidecar ERROR lines mark the destination failing in real time (`failing_since` in `/backup/status`'s `destination_health`), litestream's periodic success lines clear it, and a 15-minute probe catches quiet breakage — the banner shows "not working · failing since <time>" (e.g. credentials rotated in the provider console but not updated here).
- **Master-only.** Agents hold no platform state.

## Settings Keys

Stored in the `settings` table: `backup_enabled`, `backup_s3_endpoint`, `backup_s3_bucket`, `backup_s3_prefix`, `backup_s3_access_key`, `backup_s3_secret_key`, `backup_s3_since` (RFC 3339, restore-coverage floor for the destination). Secrets are stored plaintext — same as `cloudflare_api_token`. Encryption at rest is S3 SSE (bucket-side), not LiteBin's job.

## API (admin scope)

```
GET    /backup/status    → { enabled, available, sidecar_installed, sidecar_running, last_sync, coverage_start, dailies[], replica, s3: { configured, endpoint, bucket, prefix } }
POST   /backup/enable    → create + start sidecar (first enable pulls the image, ~30s)
POST   /backup/disable   → stop + remove sidecar (replicas kept)
POST   /backup/s3        → { endpoint, bucket, prefix?, access_key_id, secret_access_key, confirm_existing? } — validates the destination first (probe via the sidecar: credentials + already-has-files), then regenerates yml and restarts the sidecar. Credential-only updates resume the same store; a target change (bucket/prefix/endpoint/mode) starts a fresh one.
DELETE /backup/s3        → clear S3 config, regenerate yml, restart sidecar
POST   /backup/restore   → { timestamp? } — point-in-time (RFC 3339) or latest
POST   /backup/restore-local → { date } — restore of a local daily snapshot (YYYY-MM-DD)
POST   /backup/restore-point → { point_id } — restore a saved point from its snapshot file
POST   /backup/revert-restore → undo the last applied restore (stages litebin.db.pre-restore)
```

## Restore

The orchestrator runs *from* the database it would restore, so restore is a two-phase swap:

```
1. POST /backup/restore execs in the sidecar:
     litestream restore -config /data/litestream.yml -o /data/litebin.db.restored -force /data/litebin.db [-timestamp T]
2. On success the orchestrator responds 200 and exits (restart: unless-stopped revives it)
3. At boot — before the DB pool opens — litebin.db.restored is swapped in:
     old db/-wal/-shm → litebin.db.pre-restore* (one-shot safety copy)
     litebin.db.restored → litebin.db
```

The dashboard polls `/backup/status` until the orchestrator is back. Every restore checkpoints the live WAL first, and the replaced database is kept as `litebin.db.pre-restore` — "Undo last restore" stages it back through the same swap (undoing again flips back). The old `-wal`/`-shm` files move aside with it (as `litebin.db.pre-restore-wal` / `-shm`), so none of the old WAL is applied to the restored file; a revert may stage its own WAL alongside (`litebin.db.restored-wal`). After any swap the orchestrator runs `REINDEX` + `PRAGMA quick_check` at boot — litestream point-in-time restores can carry stale PK index pages (upstream [#1164](https://github.com/benbjohnson/litestream/issues/1164), repro'd on 0.5.17), and rebuilding indexes repairs them.

A requested time newer than the last write (e.g. after a disable gap) resolves to the last write — litestream semantics; the dashboard shows the resolved moment.

## Manual Backups

Manual backups (named points) are `VACUUM INTO` snapshots of the live database written to `backups/points/point-<id>.db` plus a row in `backup_points` — a consistent, lock-free (WAL) copy that needs no litestream, so they survive destination switches, disabled backup, and sidecar removal. Dashboard: the "Manual backup" button in the status header (also on the not-enabled view) opens a name modal defaulting to the current date-time; backups are listed under Restore with size, restore, and delete. API:

```
POST   /backup/points        {name}          → snapshot the live DB now
DELETE /backup/points/{id}                   → remove the row and its snapshot file
```

## CLI

```
l8b backup status
l8b backup enable
l8b backup disable --yes
l8b backup add-s3 --endpoint https://<id>.r2.cloudflarestorage.com --bucket my-backups \
                  --access-key AKIA... --secret-key ...
l8b backup remove-s3 --yes
l8b backup restore [--timestamp 2026-10-06T10:30:00Z] --yes
l8b backup restore --from-local 2026-10-12 --yes      # local daily snapshot
l8b backup restore --point 7 --yes                    # manual backup by id
l8b backup revert --yes                               # undo the last restore
```

## Resource Impact

| Component | RAM |
|-----------|-----|
| LiteBin idle (whole platform) | ~58 MB — see [Memory Usage in the FAQ](faq.md#memory-usage) |
| Litestream (only when enabled) | ~5-10 MB |

Zero containers and zero RAM for installs that never enable backup.

## Implementation

| Piece | Location |
|---|---|
| Sidecar lifecycle, exec, restart, mount detection | `litebin-common/src/docker/container/sidecar.rs` |
| yml generation, restore swap, replica status, boot reconcile | `orchestrator/src/backup.rs` |
| HTTP endpoints | `orchestrator/src/routes/backup.rs` |
| Dashboard Backup page | `dashboard/src/components/settings/BackupPanel.tsx` + `settings/backup/` |
| CLI | `cli/src/commands/backup.rs` |
| Tests | `orchestrator/src/backup.rs` (unit), `orchestrator/src/tests/backup_tests.rs` (HTTP) |

The installer doesn't create the sidecar — it exists only after backup is enabled.

## Not Covered Here

Project data (Docker volumes, uploaded images, compose files) is backed up separately: LiteBin provides backup hooks — a Rustic runner on each node plus flat export/import — for an external tool to orchestrate. See [Project Backup](project-backup.md).
