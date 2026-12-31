# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Added

- **Volume choice on project delete** — the delete modal lists every volume with a checkbox (absolute bind mounts stay listed as kept), and `DELETE /projects/{id}` accepts an optional `{ volumes: [...] }` allow-list validated against the project's own volumes; a body-less delete keeps the previous scoped-only behavior.
- **Imports read the original compose even when LiteBin can't see it** — when a scanned group's `compose.yaml`/`.env` sits on a host path invisible to the LiteBin container, a short-lived read-only helper container bind-mounts the recorded directory over the docker socket and reads the files (direct read stays first; any failure falls back to reconstruction, remote nodes do the same inside the agent).
- **Recreate consent at import** — services mounting the Docker socket no longer block the whole group: the scan flags them with per-service reasons, the group shows "needs confirmation", and a consent checkbox imports everything in one shot — flagged services are stopped and recreated sanitized (socket stripped, `DOCKER_HOST` → read-only proxy, `docker-observe` granted, runtime env baked into the stored compose), siblings adopted live. These groups are not undoable (stated up front); the API default still rejects them without `allow_recreate`. A flagged original that can't be removed fails the import before any replacement starts, and env capture skips containers that vanish mid-import.
- **Import policy preview** — `POST /scan/preview` resolves the compose an import would store and returns its compatibility findings; the review step shows a per-group "What changes on the first redeploy" card (with the resolved compose), and the project card badges imported projects until then.
- **Adopted volumes survive recreates, redeploys and deletion** — the stored import compose references each volume by its real Docker name (compose scopes spec sources: `pgdata` in a file is the volume `{project}_pgdata` on the node) and carries `x-litebin: { adopted-volumes }`, which redeploys also carry forward from the previous stored compose — so named volumes mount verbatim instead of being re-scoped to empty `litebin_{project}_*` volumes, and project delete keeps them unless they are explicitly selected in the delete modal's volume list.
- **Undo container imports** — `POST /projects/{id}/undo-import` renames the adopted containers back to their original names (never stopped) and removes the managed network, copied project dir, and rows. Available until the first redeploy (`409` after); buttons on the import results step, history list, and project card, plus an `imported` flag on project responses.
- **Import history** — adoptions are recorded in `import_history` (survives undo and deletion) and listed on the import screen with undo state; `GET /scan/imports` exposes them.
- **Imported projects behave like deployed ones from day one** — the import grants requested capabilities (`raw-ports`, `host-network`; review-screen toggles) server-side before any Docker work, applies the instance's default sleep timeout, snapshots the `.env` so it doesn't read as pending, stores each service's `depends_on`, warns on locally-built images that can't be re-pulled, and keeps the agent's project meta in sync for remote nodes.
- **Import failure rollback** — a group whose Docker work fails entirely is reverted automatically instead of leaving a partial project; if the node is unreachable, rows are kept so the orphan reaper can't sweep renamed containers.
- **Import review confirmation** — the review step shows what the import changes and what stays, requires a confirm checkbox before importing, and offers a per-project "Sleep when idle" toggle (`auto_stop`, default on).
- **Compose healthcheck `start_interval`** — now passed to Docker (needs Docker 25+ on the node).
- **Compose `restart: on-failure[:N]`** — now mapped with the retry count; unrecognized restart values fail validation instead of silently becoming `restart: no`.
- **Compose `labels:` applied to containers** — map and list forms; `litebin.*` and `com.docker.compose.*` prefixes are reserved.
- **Compose long-syntax `ports:` and ranges** — `- target:/published:/protocol:/host_ip:` entries and ranges like `"3000-3005"` now parse (normalized to short syntax) instead of failing or being dropped.
- **Compose `env_file` support** — `env_file:` entries in compose files are now honored: all three spec forms load from `projects/<id>/` beside `compose.yaml` at container start (paths confined to the project directory), values get compose-style `${VAR}` interpolation (runtime env > `environment:` > earlier env-file keys; single-quoted and `format: raw` stay literal; bare `VAR` inherits), precedence matches docker (`environment:` > env_file > runtime env), and a missing `required: true` file fails the start with its path. `l8b ship` auto-uploads referenced flat env files beside compose.yaml via the new `PUT /projects/{id}/env-files` API (agent route `POST /internal/env-files`) and lists subdirectory references for manual placement; re-deploys re-read the files so edits apply without rebuilding. Users who previously relied on pushed runtime env overriding an explicit `environment:` key should move that override into the compose file.
- **Elapsed deploy time summary for `l8b ship`** — reports the total time taken to deploy with a per-phase breakdown (`build`, `upload`, `start`) under the live URL or background-project message, excluding time spent at interactive prompts and omitting unused phases.
- **Per-node LiteBin backup cache cleanup UI** — added a dedicated **Cache** button and modal on the Nodes page (separate from Docker **Prune**) backed by `GET /nodes/{id}/backup-cache` and `POST /nodes/{id}/backup-cache/clean`, letting users inspect sizes and selectively clear `.l8b-image-cache` and `.l8b-rustic-cache` (blocked with `409` while a backup is running on that node).
- **Async local backup job endpoints** — added `POST /project-backup/local/jobs` and `GET /project-backup/local/jobs/{job_id}` (guarded by `x-l8b-job-token`, 24-hour retention) matching the agent job API; `POST /project-backup/local/backup` remains available synchronously.
- **Staged restore to agent projects** — restore bundles upload straight to the agent (master stays out of the byte path) while the project keeps running; the master verifies hashes and stops the project only for the apply. Older targets fall back to the master-relay flow.
- **HTTPS is ready sooner after a deploy** — LiteBin gets the certificate while the app builds instead of on the first visit, and `l8b ship`/`l8b deploy` end with the HTTPS status or the DNS record to add (update the server and CLI).

### Changed

- **Faster `l8b ship`** — the next service builds while the previous one uploads, and missing layers go up as one file in 16 MiB chunks (update the server and agents too).
- **Clearer `l8b ship` output** — one live status line per service, ending with its size and times; `--verbose` prints every step, and Ctrl+C cancels cleanly.
- **Faster cold `/projects/stats`** — volume `du` checks now run in the background (matching the agent), duplicate disk and DB lookups are removed, local and remote stats run in parallel, the agent caches container disk usage, and `stats_cache` warms on startup so the initial call doesn't stall for several seconds.
- **Import review shows what you're getting into** — a kept / converted / consent split: every group stored as a reconstruction is labeled "converted to compose" with the per-container `docker run` settings LiteBin cannot carry listed (`--privileged`, `--sysctls`, `--user`, custom networks…), the confirm step shows them before import, and the docs promise only the verified carry set.
- **Faster project lists** — `GET /projects` and `GET /project-backup/projects` load the per-project lookups in one batch of queries per request instead of per project.
- **Cached `/system/stats`** — serves a stale-while-revalidate cache with 10-minute disk sampling; the dashboard polls it every 12 s.
- **Single-container imports become Compose projects** — LiteBin imports containers as Compose projects only, so a standalone `docker run` container gets a reconstructed `compose.yaml` (image, command, entrypoint, runtime env, ports, volumes with `x-litebin.adopted-volumes`) and is stored — and shown in the review — as a Compose project; recreates/redeploys keep its command, env and volumes, and socket-mounting single containers are importable with recreate consent. Undo is unchanged.
- **Scan reads configured ports, not just live ones** — stopped containers keep their `HostConfig.PortBindings`, so a stopped stack scans (and imports) as a web project; only stacks with no published ports at all become background projects.
- **Unknown compose fields no longer block deploys** — unmapped fields (`pull_policy`, `secrets`, `extends`, …) report as `ignored` and deploy without them (docker-style); curated security/networking fields still block. Shown in the dashboard validate report and printed by the CLI.
- **Streaming image capture cuts image backup disk overhead in half** — `docker export` now streams directly into `blobs/sha256/` (no temporary `save_tar` spool), skipping existing layers. Preflight drops from `2× sum(pending) + 256 MiB` to `sum(pending) - reclaimable_project_cache + 256 MiB`, guarded by a 256 MiB live free-space floor during streaming.
- **Persistent Rustic metadata cache and image cache cleanup** — Rustic helper containers now bind `.l8b-rustic-cache` under the projects directory as `RUSTIC_CACHE_DIR=/rustic-cache` (falling back to `/tmp/rustic-cache`), avoiding repeated index/metadata downloads over `rest:`/`sftp:`. `prune_image_cache` also rewrites `index.json` to drop descriptors for pruned images, backups with no uploaded `image_refs` clear the project's image cache, and deleting a project removes `.l8b-image-cache/<project>/` on both local and agent nodes.
- **Split `project_backup.rs` into submodules** — reorganized `orchestrator/src/routes/project_backup.rs` into `project_backup/` (`mod`, `types`, `discovery`, `agent_tokens`, `local_backup`, `direct_import`, `restore`, `staged_restore`) with no API or behavior changes.
- **Backups skip unchanged images** — a persistent per-node OCI cache (`.l8b-image-cache/<project>` under the projects dir) lets rustic backups reuse previously captured uploaded images: no docker export, no re-hashing, near-zero image phase for unchanged projects. Integrity is verified from the OCI manifest before reuse; the cache can be deleted safely and is re-captured on demand. Backup job status and local-backup responses now report `capturedNew` / `cachedReused`.
- **Faster local Docker dev builds** — `orchestrator/Dockerfile` and `agent/Dockerfile` now persist Cargo `/build/target` and registry cache mounts, `dashboard/Dockerfile` caches the pnpm store, `.dockerignore` excludes local `target/`, `data/`, and `projects/` directories from the build context, and `docker-compose.yml` exposes `CARGO_OPT_LEVEL` and `CARGO_INCREMENTAL` build args (documented in `.env.example` for `CARGO_OPT_LEVEL=0` local builds).
- **Uploaded-image backups run on the project node** — agent and local backup jobs capture `sha256:` images locally and push the companion `/images` Rustic snapshot directly to the repository; backup responses return the image snapshot id and metadata. The master `/project-backup/projects/{id}/images` archive remains as a fallback for older nodes.
- **Agent full exports run on the agent** — the agent's `/__l8b_backup/exports` API stages project files, named volumes, and uploaded images locally, packs the flat-v4 archive, and streams it directly to the caller; the master is no longer in the bulk path for agent full archives.
- **Direct agent imports** — import/restore to an agent node streams the bundle directly from the tool to the agent's `/__l8b_backup/imports`; the master only validates/creates the pending project, mints an import-scoped token, and finalizes metadata/start. Older agents fall back to the master import flow.
- **Restore into an existing project** — the backup API can replace selected project files, Docker named volume contents, uploaded images, and configuration from a bundle of the same project, keeping its ID, routes, services, and capabilities. Component flags select files, env, volumes, images, and configuration; failures roll back files and volumes (temporary volume backups) while the project is stopped.
- **Dashboard project restore** — the Transfer page supports **Import as new project** and **Restore into existing project**, including agent-node targets. Restore targets a project and node, checks architecture compatibility, and can restore configuration (`include_config`) with conflict warnings.
- **Restore status endpoint** — `GET /project-backup/projects/{id}/restore/status` reports `restoring`, `completed`, `failed` (with the error), or `unknown` so external tools can verify background restore outcomes.

### Fixed

- **Unchanged images are skipped on Docker 29** — `l8b ship` and `l8b deploy` no longer send and load an image the server already has, and a changed one loads without exporting its old layers first (update the CLI, server and agents).
- **`l8b deploy --no-auto-stop` works for Compose apps** — the flag was ignored.
- **Deploying or deleting an app no longer drops open connections** — a delete could lose its own reply, depending on the app's name. Needs Docker 28 or newer, now the recommended version.
- **Interrupted and long uploads** — partial uploads no longer mix with the next build, and the 90-minute limit counts from the last chunk. Older CLIs can no longer resume an upload by running again.
- **App containers can no longer reach Caddy's admin API** — the unauthenticated API moved from port 2019, open to every container on a shared network, to a Unix socket only Caddy and the orchestrator/agent mount. Existing masters switch when the update's `docker-compose.yml` change is accepted, agents on their next update; until then a startup warning says so. Host port 2019 is no longer reserved, so apps with raw ports can publish it.
- **Direct container calls can no longer bypass login rate limits or spoof waker `Host` headers** — the orchestrator persists a random `X-LiteBin-Proxy` secret in the `settings` table and configures Caddy to overwrite it on every route targeting the orchestrator; `proxy_url()` strips it before forwarding requests upstream so app containers never receive it. `X-Forwarded-For` is trusted for auth/device rate limiting only when the header matches, falling back to the TCP peer IP otherwise, and direct non-platform `Host` requests to the waker are rejected with `403`.
- **A failed image pull no longer takes the running app down** — deploys, compose deploys and "redeploy with pull" fetch images before removing any container, on the master and on agents. Partial compose redeploys now pull their images too, and an agent reports a failed pull instead of logging it and failing at container create.
- **Deploys hold the project lock until they finish** — the lock was released when the request returned, so a second deploy, a wake or a stop could change the same containers mid-deploy.
- **The janitor respects busy projects** — it takes the project lock, re-checks idleness under it, and one failing project or route sync no longer strands others marked stopped with their containers running.
- **A database error can no longer delete DNS records or drop routes** — Cloudflare sync, route sync, split-DNS zones and the project metadata pushed to agents abort when a read fails, instead of applying an empty or partial result.
- **Crashed compose services on agents are detected again** — the agent's health check looked containers up by name using their ids, matched none, and left visitors on the waiting page when only the public service was down.
- **Request bodies over 10 MiB get a `413` while an app is asleep or waking** — they were silently forwarded empty.
- **Redeploys fail on a database error instead of falling back to defaults** — sleep settings, resource limits, target node and raw-port access could be reset by one failed read. Migration, export and delete likewise refuse to run on an incomplete image or volume list.
- **Deleting an imported project no longer destroys its adopted volumes** — the compose-project delete path fetched every recorded volume itself and passed it to cleanup, bypassing the adopted-volume filter that only the single-service path had; project delete now always uses the validated volume allow-list.
- **Named Docker volumes import by name, not host path** — scanned volume mounts now record the volume's Docker name (Docker reports the daemon-internal `/var/lib/docker/volumes/…` path as the mount source), so the stored compose references the volume by name and the adopted-volumes block matches it, instead of a path coupled to the daemon's storage layout.
- **Imports stop pinning image-provided settings into the generated compose** — env, labels, command and entrypoint that merely came from the image (versions, `PATH`, docker's injected `HOSTNAME`, `maintainer` labels, default entrypoints) are no longer copied in; they re-apply from the image on every recreate instead of overriding a newer image's values with stale copies.
- **Import failure paths tell the truth** — an unparsable original compose.yaml is stored with a visible warning (not a silent first-redeploy failure), a failed recreate no longer says "start it manually" from artifacts the rollback removed, empty groups are rejected upfront with a 400, and batch-validation errors render as messages instead of a raw JSON blob.
- **Import screen nits** — the history list clears stale errors and shows load failures, concurrent undos keep their own spinner, repeated identical errors collapse into one line with a count, background groups hide the no-op sleep toggle, and the confirm panel qualifies its "never stopped"/undo claims when consented recreates are in the batch.
- **Docker-run imports keep `--restart`, `--network host`, and `--label` values** — captured from docker inspect into the reconstructed compose; host-network groups import as background projects with the host-network capability required up front.
- **Reconstructed import compose keeps the port protocol** — a `-p 53:53/udp` publish was stored as plain TCP and broke on the first recreate; the generated `ports:` now carry the protocol.
- **A failed remote import is no longer unrecoverable** — a rollback that couldn't reach the node left the row stuck at `Importing`, which undo and start both refuse; it now transitions to `Degraded` (both guards accept it), with a startup migration healing rows already stuck.
- **The agent validates project ids on its import/env endpoints** — undo-import joined the request's `project_id` into a filesystem path unvalidated (`".."` would recursively delete the projects directory); the DNS-label rule now lives in `litebin-common` and every agent handler writing under `projects/` enforces it (defense-in-depth behind mTLS).
- **All-recreate imports no longer fail spuriously** — a group whose every service is recreate-flagged (e.g. a lone socket-mounting service) adopts nothing, which the failure check misread as a total failure and rolled back; failure is now detected from the Docker work/recreate errors themselves. A genuine failure's rollback also removes the sanitized replacement containers and docker-observe sidecar it created instead of leaving them to the orphan reaper, and no longer reports a bogus "nothing to rename" for the removed originals.
- **Reconstructed import compose keeps the container command** — when no compose file is reachable from the orchestrator, the import reconstructs one from docker inspect; it dropped `command`/`entrypoint`, so recreated or redeployed services fell back to the image default (e.g. a bare `sh` exiting immediately). Both are scanned and carried into the stored compose now.
- **Recreated imports count and badge** — the result step's "N containers imported" now includes the sanitized replacements (previously "0 containers"), recreated groups show the `imported` chip (provenance now also checks import history, since their rows carry no adoption markers), and the result step no longer offers an Undo button the API would reject — it states delete-is-the-exit instead.
- **Single-service redeploys/starts no longer drop the imported flag** — the image-deploy and start paths wrote their `project_services` row with `INSERT OR REPLACE`, wiping the import adoption markers (and with them the "imported" chip and undo window); they now use a column-listing upsert like the compose path.
- **Imported projects stopped within minutes of import** — imports didn't set `last_active_at`, so the idle janitor treated them as instantly idle; imports stamp it now, and the janitor anchors missing timestamps at project creation.
- **Undo is race-free and its UI state can't lie** — undo now takes the per-project lock (a concurrent start can no longer be orphaned mid-undo) and blocks while the project is `Pending`/`Starting`; the row delete and the history mark commit in one transaction; remote imports keep the master-side `projects/<id>` copy complete and undo/rollback removes it; `undoable` / `imported` chip mirror the undo guard exactly, so they no longer show undoable after a per-service restart or on a new project that reused a deleted import's id (all-recreated groups now answer `409` instead of a confusing `400`).
- **Compose env semantics match docker** — null-map `environment: KEY:` entries inherit from the runtime env like the list form (and never leak as literal vars); merging captured env into an explicitly null/scalar `environment:` no longer drops the keys; the import preview interpolates with the env the import will use, so `${VAR}`-driven findings match the real deploy; `on-failure5`-style invalid restart policies no longer parse as infinite retry.
- **CLI/dashboard nits** — staged compose redeploys no longer upload compose env files twice; env-file names are validated before being read from disk (`../../x` references are rejected unread); `l8b ship`'s restart-policy parser rejects malformed `on-failure` suffixes; a compose rescan clears stale compatibility previews and a result-step undo refreshes the import history.
- **CLI deploy polling now reports stopped/degraded/completed states directly** — `l8b ship` no longer shows *"Deployment is taking longer than expected"* when a deploy finishes in `stopped`, `degraded`, or `completed`; it reports the outcome with `l8b status`/`l8b logs` hints and only prompts `Wait`/`Detach` on an actual timeout.
- **Partial compose redeploy no longer wipes untouched services in the DB** — redeploying a single service now preserves the state and runtime details of the other services in the project.
- **Avoid panic in multi-service start on missing run-plan config** — `start_services` now logs a warning and skips a service if it's absent from `configs_map` instead of indexing directly and panicking.
- **CLI image compression now runs only when needed** — builds no longer gzip the full image tar and all layers up front; only the missing layers (or full tar for full uploads/`--keep-tar`) are compressed, using buffered I/O.
- **CLI staged start could fail on a stale connection** — lowered the HTTP client's idle pool timeout, enabled TCP keep-alive, and added a one-time retry on transport errors when starting a staged project.
- **Compose deploy build output showed compressed size instead of full image size** — it now prints the uncompressed size before upload so the compression step is clear, matching single-service deploys.
- **Backup and restore consistency, concurrency, and cache pruning** — fixed staged restore `/apply` token verification (using `x-l8b-job-token`), accepted `"success" | "completed"` when polling agent import jobs, fixed agent full-export volume hashing after directory rename, passed updated staging session state (`was_running`, `stage_job_id`, `stage_status_token`) to the apply monitor so rollbacks restart previously running projects, wrapped `apply_manifest_config` in a DB transaction, enforced staged-restore and per-project concurrent-backup guards, dropped unsupported `local:` repos from local backups, pruned expired agent export jobs and unreferenced image cache blobs, added `--ignore-inode` for staged project backups and `--host litebin` for image backups, preserved Unix UID/GID ownership on restore, and swept `.l8b-staging-*` / `.l8b-restore-*` leftovers at startup.
- **Restore failed with "volume is in use"** — stopped containers of the target project still held its volumes; restore now removes them before replacing volume data and the start step recreates them.
- **Duplicate staged-restore apply monitors** — session polls no longer start extra monitor tasks; one monitor runs per session and a master restart resumes it once.
- **MCP server supports progress notifications and request cancellation** — `l8b mcp` now runs `tools/call` asynchronously without blocking stdin, streams `notifications/progress` from stderr (with a 10s heartbeat) when `_meta.progressToken` is provided, and terminates the child process on `notifications/cancelled`.
- **MCP `deploy` schema documents Compose auto-detection** — the `deploy` tool description in `l8b mcp` and `docs/llms.txt` now mention `compose.yaml` / `docker-compose.yml` auto-detection alongside `Dockerfile` and the Railpack fallback.
- **Incremental redeploys no longer strand the old `l8b/<project>-<service>` tag** — layered uploads loaded rebuilt images untagged, leaving the service tag pinned to the first build where project delete never found it; layered commits now retag the service tag onto the loaded image, matching full-upload behavior.
- **CLI no longer uses another server's destination node** — `l8b ship` and `l8b deploy` resolved the default node from the active destination even when it belonged to a different server, so new deploys could fail with `cannot determine the target node architecture`; node lookup is now scoped to the selected server.
- **Restore consistency fixes** — configuration-only restores now replace `compose.yaml`/`metadata.json` without touching project data, local restores apply manifest configuration before image ref repoints, agent restores refresh the master's `compose.yaml` copy and `.env` after config restore, and staged imports/restores log completion markers so progress modals and restore status polling settle correctly.

## [0.5.4] - 2026-12-23

### Fixed

- **Large project-image backups could exhaust master memory** — `/project-backup/projects/{id}/images` now streams the image archive instead of loading it into RAM, spool cleanup runs off the async runtime, partial spool directories are removed on errors, and stale `backup-images-*` directories are swept at boot.
- **Image capture rescanned Docker-save tars per layer** — `capture_image_sync` now indexes tar members once and seeks directly to manifest, config, and layers, cutting CPU/IO for multi-layer images.
- **Crash-left local backup stages** — master and agent startup now remove stale `.l8b-backup-stage-*` directories left by a killed backup.

## [0.5.3] - 2026-12-22

### Added

- **Each docs guide is a page of its own** — every guide has its own address at `l8bin.com/docs/<name>`, with its content, title, and description in the page for search engines to read; the sitemap and `robots.txt` are written at build time. The earlier `/docs/#guide` addresses still open the guide and are replaced by its own.

### Changed

- **Site addresses without a trailing slash** — `/docs` and `/live` replace `/docs/` and `/live/`; the old forms redirect.
- **Docs brought up to date** — the guides and API descriptions are corrected against the code, including the retire-domain endpoint, which leaves DNS records untouched; the project-migration and backup-enablement plans, both shipped, are replaced by the `master-migration` plan and the Project Backup guide; the split-horizon DNS plan by a Same-Host Reachability architecture doc and its open-items plan.

### Fixed

- **Agent "Update" badge stayed stale until browser refresh** — `invalidateUpdateChecks()` now clears the 5-minute client-side `checkUpdates()` cache on update/restart triggers, manual refreshes, and `AgentUpdateModal` close/completion.
- **Local Rustic backups failed on rootless project files** — backup helpers now retain the minimal capabilities needed to read container-owned `0600` files and preserve ownership on the staged copy.
- **Docs page styling around the API reference** — the reference no longer turns the page grey and recolors text selection once it has loaded; it is now always dark (the light/dark switch is gone) on the site's dark colors, it scrolls inside its own area so the top bar stays in place, and section links open below the top bar without scroll animation.

## [0.5.2] - 2026-12-21

### Changed

- **Automatic old image cleanup on update** — `install.sh` and `install-windows.ps1` now prune unused previous `mtsandeep/l8bin` images after a verified update.
- **Smaller orchestrator & agent Docker images** — dropped `curl` from the runtime image and excluded unused-architecture binaries in `Dockerfile.runtime`.

### Fixed

- **Windows host self-update error** — `POST /updates/master` and agent `POST /update` now return a `400` pointing to `install-windows.ps1 -Update` instead of a Docker bind-mount error, and `GET /updates` reports `can_self_update_master: false`.
- **Agent "update available" badge lagged after agent restart** — agent `GET /update/status` now includes its live `version` and `GET /updates` syncs `nodes.version` immediately rather than waiting for the next heartbeat.
- **Agents page transient connection errors & unnecessary `/demo` calls** — `NodesPage` now retries once on transient fetch errors and clears the error banner on recovery, and `ProjectCard` only fetches `GET /projects/{id}/demo` when `demo_mode` is enabled.

## [0.5.1] - 2026-12-21

### Added

- **Project-backup node list endpoint** — `GET /project-backup/nodes` lists non-decommissioned nodes with status and architecture for backup/import target selection, available to session and backup-scoped tokens.

### Changed

- **Project card node badge shows node name only** — removed the IP/host suffix from the **Node** row on dashboard project cards.

### Fixed

- **Dashboard relative timestamps could show negative seconds** — `timeAgo` now clamps `Date.now() / 1000 - timestamp` at `0` so minor client/server clock skew renders `0s ago` instead of negative values like `-3s ago`.
- **CLI runtime secrets path mixed separators on remote deploys and printed node UUID** — `l8b` now uses `/` consistently for remote `~/litebin/projects/<id>/.env` and `./litebin/projects/<id>/.env` paths and displays the target node's name instead of its ID.

## [0.5.0] - 2026-12-21

### Added

- **Rustic project backups and backup-scoped tokens** — local and agent project backups via `/project-backup/*`, agent `/__l8b_backup/*` runner, backup-only deploy-token capability with dashboard preset, and uploaded-image companion snapshots.
- **Published Docker images and manual Compose bundle** — multi-arch `mtsandeep/l8bin:<tag>-orchestrator/-agent/-dashboard` images published on release with Docker Hub docs sync, versioned Compose files attached to GitHub releases, and installer/update image pulls with legacy-installer guidance for releases before v0.5.0.
- **Source-side age-encrypted project exports** — exports accept an `age_recipient` using age v1.4.0/hybrid keys, enabling the encrypted full-tar archive fallback.
- **CLI `--build` and `--pull` flags** — `l8b deploy` and `l8b ship` now support `--build` (build Compose services even when `image:` is set, with an interactive prompt on `l8b ship` redeploys) and `--pull` (force-pull registry tags).
- **Lifecycle & Docker-equivalent docs** — documented **Start**, **Stop**, **Restart**, and **Redeploy** alongside their Docker / Compose equivalents.

### Changed

- **Flat v4 export/import bundles** — exports and imports now use a single flat `.l8b.tar.gz` format with manifest, project, volumes, uploaded images, and footer; restore bundles download and import as new projects, and the old export-directory API (`/exports/dirs`) is removed.
- **Backup documentation refresh** — backup plans and roadmap now document LiteBin backup enablement for an external tool: Rustic runner, agent runner, export/import, and restore-by-import flow.
- **Dashboard **Restart** & **Redeploy** controls** — unified **Recreate** wording under **Restart** and added a **Pull latest image** option (checked by default) to redeploy modals.
- **Consistent `force_pull` across master and agent nodes** — single-service and Compose deploys now honor explicit `force_pull` on both master and agent paths.

### Fixed

- **Single-service dashboard Redeploy skipped pulling on master & could delete active volumes** — `RedeployModal` now sends `force_pull` instead of `cleanup_volumes`, and volume deletion was removed from `PUT /deploy`.

## [0.4.43] - 2026-12-17

### Changed

- **Split `litebin-common/src/image_layout` into submodules** — broke `image_layout.rs` into `mod.rs`, `archive.rs`, `assets.rs`, and `tests.rs`, deduplicating blob verification (`write_verified_blob`), `docker save` manifest/config reading, and OCI tar assembly (`write_oci_tar`).

### Fixed

- **Resolve containerd-backed OCI image IDs during layer planning & `docker load`** — `plan_layer_upload` now checks both `config_digest` and `manifest_digest` so unchanged images already loaded under their manifest digest skip upload, and `load_partial_image` resolves the image ID reported by `docker load` instead of assuming `config_digest`.
- **Match compressed OCI `tar+gzip` layer manifests to hydrated `diffID` blobs** — `write_partial_image_tar` now falls back to `config.rootfs.diff_ids` when `manifest.layers` references compressed digests and updates the tar's OCI manifest/index to match.

## [0.4.42] - 2026-12-17

### Fixed

- **Hydrate cached layers from the node's Docker store on incremental deploys** — before `docker load`, the node extracts any already-present layers from its local Docker store into the upload blobstore (fixing `404: No such image` on config/env-only rebuilds), and `l8b` prints `Skipping layers (0 needed)` when all layers are already on the node.

## [0.4.41] - 2026-12-17

### Added

- **Export directory mode & sync API** — `POST /projects/{id}/export` accepts `layout: "tar" | "dir" | "both"` to write an unpacked export directory (manifest, project tree, volume trees, and deduplicated OCI image layout with a `LAST_OK` commit marker). `GET /exports` lists committed directories alongside tar bundles, and `GET /exports/dirs/{dir}` / `GET /exports/dirs/{dir}/file` expose entries, SHA-256 hashes, and file streaming for incremental backup tools.
- **Layer-deduplicated image deploys** — image uploads check the target node's layer inventory (`GET /nodes/{id}/layers`, `POST /nodes/{id}/layers/check`) and upload only missing layers, config, and manifest (falling back to full-tar upload when unavailable).

### Changed

- **Public service picker highlights the current service on redeploy** — when `l8b ship` prompts for a public service on a multi-service redeploy, the currently configured public service is listed first, pre-selected, and marked `(current)`.

### Fixed

- **Stale services & single-image containers left behind on compose redeploys** — full compose redeploys now remove `project_services` rows for services dropped from `compose.yaml` and clean up prior `litebin-<project>` single-image containers on both master and agent nodes; redeploying a compose project as a single image is rejected with `409 Conflict`.
- **`l8b ship` deployed to the wrong project when using `l8b.toml`** — selecting the `l8b.toml` project in `Deploy to` now matches by project ID instead of indexing into the server's project list.
- **Env-templated Compose ports (`${VAR:-default}`) broke public-service detection and port stripping** — `compose-bollard` and `l8b` now expand port templates so services like `${PORT:-8080}` are not treated as host mappings and appear in public-service selection.
- **Container scan showed LiteBin's own `l8b-*` helper containers** — `scan_foreign_containers` now excludes `l8b-*` containers (`l8b-updater-master`, `l8b-updater-agent`, `l8b-du-*`, `l8b-transfer-*`) and `litebin.sidecar`-labeled containers alongside `litebin-*` containers.
- **Incremental image upload assembly & zero-match fallback** — fixed `write_partial_image_tar` failing with `os error 2` when reading staged blobs from a flat blobstore, and skip incremental per-layer uploads in favor of a direct full-tar upload when `0` layers are cached on the target node.

## [0.4.40] - 2026-12-15

### Added

- **Custom access token labels** — tokens now support an optional `label` alongside their `name` (set during creation or edited inline in **Settings → Access Tokens** via `PATCH /deploy-tokens/{id}`), making it easy to tell tokens apart without renaming them.

### Changed

- **Domain change modal hides Temporary mode when already on a temporary domain** — when the platform domain is already a `sslip.io` / `nip.io` tryout domain, **Settings → General → Change** omits the **Temporary mode** toggle and opens with an empty **New domain** field ready for a custom domain.

### Fixed

- **`l8b ship` failed after re-pairing with a project-scoped token** — when expired credentials were replaced inline with a project-bound deploy token, `l8b ship` still requested `GET /projects` (`403 Forbidden`) instead of switching to the scoped project flow.

## [0.4.39] - 2026-12-14

### Added

- **Read-only compose viewer** — the App settings popover shows the master's stored `compose.yaml` (comments and formatting preserved) with `environment`, `build.args`, and sensitive `labels` values redacted, plus the host path for SSH edits. Also available to read-scoped tokens via `GET /projects/{id}/compose`.

### Changed

- **Consistent dashboard modals** — every modal now uses one of two widths (narrow `max-w-lg` / wide `max-w-3xl`) and a shared top offset for top-aligned dialogs.
- **One waker protocol for both routing modes** — the responses, container proxy and held-request flow that the orchestrator and agent wakers each carried a copy of now live in `litebin-common/src/waker.rs`. Requests are answered as before, apart from the fixes below and two alignments on agent nodes: the failed-wake page now sends `Retry-After: 30` (matching the page's own refresh), and retiring a finished wake guard no longer removes a newer one that is still waking.
- **Rust 1.100.1 and refreshed dependencies** — the toolchain moves up from 1.94.1 and the lockfile to the latest compatible versions, clearing 36 of the 41 published security advisories that matched the old lock.
- **sqlx, the session stack and jsonwebtoken on their current majors** — sqlx 0.9 brings the bundled SQLite from 3.46 to 3.54, and jsonwebtoken 12 follows.
- **Smaller release binaries** — release builds strip their symbols: Linux binaries are 23–29% smaller, and panic backtraces in Linux release builds no longer list stack frames.
- **Stricter build setup** — dependency versions live in `[workspace.dependencies]`, CI runs `cargo audit` on dependency changes and weekly, `unsafe` is denied workspace-wide, and `unwrap()`, `expect()` and narrowing casts are denied in the agent, the CLI and the compose parser.
- **No `unwrap()` or narrowing casts left in the orchestrator or the shared library** — the lints are now denied there too instead of switched off; a panic or a truncated port can no longer hide in server code.
- **One error shape for the whole API** — every error from the orchestrator and the agents is `{"error": "…"}` JSON, including the endpoints that answered in plain text or with a bare status. A request that cannot be parsed still gets a plain-text error.

### Fixed

- **Stopped compose services restarted on a host reboot** — `restart: unless-stopped` was mapped to Docker's `always`; it now maps correctly, so a stopped or slept service stays stopped. Existing containers pick it up when recreated.
- **Orchestrator waker 503s for API clients were labelled `text/plain`** — the `starting`, `pending`, `unconfigured` and `offline` JSON answers are now served as `application/json`, as they already were on agent nodes.
- **Waker pages on agent nodes had no declared charset** — the waiting, error and offline pages contain `…` and `—`; they are now served as `text/html; charset=utf-8`, as they already were on the orchestrator.
- **A panic no longer leaves a shared lock unusable until restart** — long-lived `std::sync` locks are now taken through `litebin_common::sync`, which ignores the poisoning flag.
- **Slow operations no longer stall other requests** — password hashing, bind-mount `chown` at container start, upload chunk writes and project-folder deletion run off the async runtime, and the agent's `/health` refreshes only memory and CPU instead of every process.
- **Server errors are no longer silent** — every 5xx from the orchestrator or an agent is logged with its request, status and message. Errors passed on from an agent or printed by the CLI now show the server's reason instead of raw JSON.
- **A database failure answered 404 or 400** — on the container-scan and registry endpoints it is now a 500, and a duplicate registry name gets a message that says so.
- **A failed multi-service start cleans up after a panicked service** — the rollback now still sees the containers a panicked task started.
- **Remote node volume stats queries used relative paths** — `AgentClient` volume-usage and anonymous-volume lookups now prepend the agent base URL, fixing silent failures when polling remote node stats.
- **CLI `--json` leaked human output** — `l8b env push --json` (including MCP `env_push`) and `l8b status --json` (without `--project`) now emit a single JSON object on stdout, and `env push --apply` formats the project ID in its pending-start message.
- **Debug CLI stack overflow on startup** — `l8b` runs its async entrypoint on an 8 MiB stack so unoptimized debug builds do not overflow smaller OS default stacks.

## [0.4.38] - 2026-12-10

### Added

- **Architecture-matched GitHub runners** — linked projects on arm64 nodes render `runs-on: ubuntu-24.04-arm` for native arm builds (x64 keeps `ubuntu-latest`). Re-link or toggle auto-deploy to update existing workflows.
- **Target platform logging** — CLI deploy logs now print the target platform, node, and whether the build is native or cross-arch.
- **Update prompts where you are** — Settings → General shows an update bar and the footer a small `vX.Y.Z available` badge, both linking to About. Backed by a cached `/updates` check that skips agent probing.

### Changed

- **Repo list is newest-first** — org installs page `/orgs/{org}/repos?sort=pushed` (GitHub sorts); other installs read GitHub's pages and sort by last push, up to 1,000. 100 repos per response.
- **Repo picker pages 10 at a time** — **Prev / Next** over each batch, fetching the next 100 on demand; searching pulls the remaining pages (capped at 1,000) instead of only the loaded ones.
- **UI copy and layout polish** — clearer labels and messages in export/import flow, and the "Upload bundle" button no longer wraps in narrow windows.

### Fixed

- **"Deploy now" looked stuck** — the runs modal shows a pending row immediately, polls every 2.5s, and swaps in the real run when GitHub lists it (60s fallback). The button stays disabled so a second click can't queue another run.
- **GitHub deploys to arm64 nodes shipped amd64 images** — `GET /projects/{id}` now reports `target_node` and `target_architecture` so project-scoped deploy tokens (which cannot read `/nodes`) build for the right platform, failing fast if unknown.
- **Cross-arch builds on x64 GitHub runners** — registers QEMU binfmt emulation automatically on GitHub Actions when the target platform differs from the runner.

## [0.4.37] - 2026-12-07

### Added

- **First-run setup code** — a fresh server can only be claimed with a one-time code: `POST /auth/register` answers 403 without it until the first admin exists. The installer ends with a setup link, `litebin-orchestrator setup-code` prints a new code, and only a hash is stored.
- **Headless install** — `master --domain <domain>` (or `--auto-domain` for the sslip.io tryout) installs without prompts and ends with the setup link, so an agent can install a server and the owner creates the admin account and approves the agent from one link. `--create-admin` creates the `admin` account with a generated password on a terminal only; an interactive install asks whether to create it there or in the browser (Windows: `-CreateAdmin`).
- **Pairing approval warnings** — the connect page pre-selects the scope the client asked for; approving `admin` needs a confirm, and `manage` gets a short notice.
- **`setup` MCP tool takes a setup code** — `{"server": url, "setup_code": code}` returns an approval link that creates the admin account and then shows the approval.

### Changed

- **Installer on an existing install** — a run with master flags now stops with "already installed" instead of entering the update flow.
- **Installer's closing step** — prints the setup link, says when an admin account already exists (log in with it), or fails with the real error instead of telling the user to run `setup-code` by hand. That call is retried while the orchestrator starts, and the closing output is styled to make the next step stand out.

### Fixed

- **Windows CLI builds with a relative `--path`** — `docker run -v <dir>` treated the relative path as a named volume (auto-created empty), so Railpack detected nothing and the build failed. Mount sources are now made absolute first.
- **OpenAPI spec understated token access** — 90 operations that accept access tokens were declared session-only. Auth is now declared per route group, with a test keeping it in step with `app.rs`; `llms.txt` and the API reference no longer list token CRUD under `admin` scope.
- **`setup` MCP tool picked up `L8B_SERVER` / `L8B_TOKEN` from the environment** — a plain status call could start pairing or bind the workspace where those are set.

## [0.4.36] - 2026-11-30

### Changed

- **Edge compression on every proxy route** — generated Caddy configs now prepend an `encode` handler (zstd preferred, gzip fallback) to every `reverse_proxy`, so the dashboard SPA/API, landing, wake pages, and user apps that don't compress themselves are compressed at the edge. Responses already encoded upstream, 206 partials, tiny bodies, and non-text content pass through untouched. The agent's sleeping-custom-domain route lookup scans all handles instead of assuming the proxy is first, and the static fallback `Caddyfile` gains `encode zstd gzip`.
- **Dashboard caching, security headers & prod CORS** — the dashboard nginx now serves hashed `/assets/` with `Cache-Control: immutable, max-age=1y` (no more per-visit 304 round-trips) and `index.html`/deep links with `no-cache`, and sends `nosniff`, `X-Frame-Options`, `Referrer-Policy`, and host-scoped HSTS on every response. Permissive CORS (`Access-Control-Allow-Origin: *`) was a dev leftover — prod is same-origin — and is now debug-only.

### Fixed

- **Stuck `error` status** — `error` counted as transient, so neither the local Docker sync nor the agent-reported stats sync could ever clear it: a node reboot or partial start left running projects flagged `error` until a manual recreate. Both paths now heal error from live state, the stats poll includes error projects, and error cards get a **Start** button. In-flight states (deploying/starting/stopping) stay protected.

## [0.4.35] - 2026-11-30

### Added
- **Agent update modal & staged restart UI** — Nodes page now opens a dedicated agent update modal with live logs, **Restart now / Restart later** staging, and **Updating… / Restart now** node card actions.

### Fixed
- **Root-owned files after dashboard-triggered updates (`docker:cli` helper)** — the helper runs as container root against the bind-mounted install dir, breaking later non-root updates on its root-owned output (`dashboard/dist/`). The helper now restores the dir's original owner on exit, and `install_dashboard_package` self-heals existing leftovers via a one-shot `chown` container.
- **Agent `Restart now` no-op on staged updates (`install.sh`)** — `update_agent` exited with "Already at v\<latest\>" without applying a staged update (only master had the pending-apply branch); agents now rebuild+restart via a shared `apply_agent_update`.
- **Stuck restart button after a successful apply** — `has_pending_update` compared the updater's *finish* time against the service's creation; an apply recreates the service during the run, so `pending_restart` stayed true forever. Pending now means the service container predates the updater run's start (fixes master and agents).
- **Updater timestamp check in `docker:cli` (`install.sh`)** — parse Docker ISO-8601 timestamps with BusyBox-compatible `date -u -D` (with GNU fallback), fixing false `pending restart` detection and false restart-failure errors.
- **Dashboard update logs** — strip ANSI color escape codes from updater container output.
- **False `raw-ports` start gate on public compose services** — `capabilities::status_list_for_project` (and `missing_for_start`) now passes the project's `is_background` flag and `public_service` name to `analyze_compose_yaml_for_workload` instead of hardcoding `is_background = true`, matching deploy-time validation so stopped web apps with `HOST:CONTAINER` ports on their public service can be started without falsely requiring `raw-ports`.

## [0.4.34] - 2026-11-29

### Fixed
- **Batch remote volume `du` & stale-while-revalidate `/projects/stats`** — added `POST /volumes/batch-usage` on the agent (returns cached `du` sizes immediately and refreshes stale/missing volumes in a single background task), eliminating per-volume HTTP round-trips from master to agents; `/projects/stats` now also serves stale `stats_cache` immediately while refreshing in the background.
- **RAM-tiered `du` probe budget in `/projects/stats`** — local volume disk-usage refreshes now scale with project count (`ceil(projects / 10)`) and are capped by host RAM (`1..=3` on `< 1 GB` RAM hosts, `1..=12` on `>= 1 GB` RAM hosts) with stale-while-capped fallback so cold starts and 10-minute `USAGE_TTL_SECS` expiries stagger naturally across polls.
- **Volume disk-usage `busybox` probe failures & 5s retry storm** — `volume_usage_bytes` now mounts `/volume:ro` with `DAC_READ_SEARCH` so `du -sb` can traverse non-root `0700` volume directories (and captures `stderr` on parse failures), while `volume_bytes` logs a warning and negative-caches errors for `USAGE_TTL_SECS` instead of respawning `busybox` probes on every `/projects/stats` poll.
- **Deploying with runtime env vars from the Dashboard** — `POST /deploy/compose` and `POST /deploy` now accept `env` directly and write `.env` before starting containers, eliminating the extra env + recreate calls that raced with the active deploy (`project is already deploying`).
- **Non-root bind-mount `chown` inside containerized LiteBin** — `chown_bind_mounts` now operates on the container-local `projects/` path instead of `host_projects_dir`, so relative bind mounts (`./...`) are created and chowned on the actual host-mounted directory when LiteBin runs inside Docker.

## [0.4.33] - 2026-11-29

### Added
- **Self-update from Dashboard and CLI (`l8b update`)** — added stable-channel update checks (`GET /updates`), staged self-updates and container restarts for master (`POST /updates/master`, `POST /updates/master/restart`, `GET /updates/master/logs`) and agents (`POST /nodes/{id}/update`, `POST /nodes/{id}/restart`, `GET /nodes/{id}/update/logs`), `l8b update` (`--check`, `--server`, `--agent`, `--all-agents`, `--restart`, `--restart-only`), and update status in `l8b version` / `l8b status`.
- **Dashboard self-updater** — added an in-app updater in **Settings → About** with live progress and logs, optional deferred container restart (**Restart now / Restart later**), and pending-restart / in-progress status banners.

### Changed
- **Centralized release & repository URLs** — consolidated repository, release, download, and installer URL constants in `litebin-common::version`.
- **Janitor-safe updater containers & concurrency guard** — named detached updater containers `l8b-updater-master` and `l8b-updater-agent` with the `litebin.sidecar` label (documented in [docs/architecture/scale-to-zero.md](docs/architecture/scale-to-zero.md)) so `reap_orphaned_containers` never sweeps them, and rejected concurrent update runs with `409 Conflict`.

## [0.4.32] - 2026-11-29

### Added
- **Shared demo visitor details** — shared-mode demo traffic now captures browser, OS, device, bot flag, referrer, landing path, and per-page hits per IP, matching session-mode visitor details in the Demo instances modal.
- **Edit nodes & local IP display** — added `PATCH /nodes/{id}` and an Edit action on the Nodes page to update an agent's name, host/IP, port, or region (and the local node's name, public IP, or region); the local node card now displays its public IP instead of `localhost`.
- **Default push registry (`push target`)** — Settings → Registries now lets you mark one registry as the default push target (`is_push_default`); `POST /registries/{id}/test` also verifies push permission (`POST /v2/litebin-probe/blobs/uploads/`) when enabled. When set, `l8b build --push`, `l8b deploy`, and `l8b ship` (single-container and Compose) automatically push built images to that registry and deploy from it instead of uploading tarballs.
- **`l8b build` and `l8b deploy --image`** — `l8b build` builds a project locally (Dockerfile or Railpack) with optional `--tag`, `--push` (OCI via `skopeo` when available, or `docker push`), `--insecure`, `--platform`, and `--keep-tar` without requiring a LiteBin server login; `l8b deploy --image <ref>` deploys an existing registry image directly without rebuilding or uploading.

### Changed
- **Demo bar** — wraps full banner text on mobile instead of truncating, hides the reset clock time on shared demos (countdown timer is session-only), and adds `Minimize demo bar` / `Expand demo bar` tooltips.
- **Resource limit controls and defaults** — replaced the memory/CPU sliders with side-by-side stepper inputs (`256 MB` / `0.5 vCPU` steps) and a `Max` (unlimited) checkbox; initial setup now defaults to `1024 MB` / `1.0 vCPU` (or `256 MB` / `0.5 vCPU` on `< 1 GB` RAM hosts)
- **Compose capability & validation UX** — improved the capabilities and compatibility findings layout on the Compose validation screen.
- **Dashboard UX polish** — uniform project card stats height and padding, node IP display with local fallback, and automatic log scroll on initial load and updates.

### Fixed
- **Multi-service resource limits & redeploy persistence** — editing memory/CPU on a project card now applies to all services in the stack, dashboard overrides persist across compose redeploys while `compose.yaml` values still apply initially, and compose deploys from the dashboard save their chosen resource limits.
- **Staged compose & bundle import capability flow** — staged projects now show a Start button and Environment action on the project card, the deploy progress modal stops its spinner and elapsed timer once staged or complete, and importing a bundle with ungranted capabilities lands in `unconfigured` (staged) instead of failing with `error`.

## [0.4.31] - 2026-11-26

### Added
- **Variant compose stacks** — `ship` picks the compose file when a repo carries several and remembers the choice; `--compose` (repeatable, `ship`/`deploy`) or a `compose` key in the config deploys one file or several merged in order.
- **Multiple deploy destinations** — `l8b dest` manages named targets (server + project) in `l8b.toml` and the gitignored `l8b.local.toml`; `ship` offers the list when several exist, every command follows the active one, and a deploy to an unsaved server offers to save it as a destination.
- **Deferred capabilities** — a deploy requiring un-granted capabilities can stage instead of aborting after the build/upload work is done: the project, images, and compose are stored on the server, and starting stays blocked until the capability is granted (Settings → Capabilities). CLI prompt option and `--defer-capability`; dashboard "Deploy without granting" toggle.
- **Remove host ports** — explicit `HOST:CONTAINER` mappings can be rewritten to container-only so the compose stops requiring raw-ports (services stay reachable inside the stack): offered at the deploy prompt (CLI `--strip-host-ports`, dashboard deploy form) and as a button on the raw-ports card in Settings → Capabilities for already-deployed projects.
- **Consistent capability enforcement** — start and auto-wake now refuse with a clear error instead of silently running without host ports or the Docker socket, and any capability grant/revoke syncs to agents immediately.
- Capability reference page ([docs/topics/capabilities.md](docs/topics/capabilities.md)) and FAQ entry "Why is my deploy asking for raw-ports?".

### Changed
- **Consistent server picker in `l8b ship`** — `ship` always shows the server menu (destinations, `l8b.toml` server, other logins, and "Add a new server…") with `l8b.toml` / the active destination defaulted; the project menu defaults to `l8b.toml` only when the chosen server matches.
- **Demo instance ids carry a `l8b` marker** — the shared, edit and session-pool instances of a demo are now `{parent}-l8b-shared`, `{parent}-l8b-edit-xxxx` and `{parent}-l8b-demo(-2, -3, …)`, so they can't collide with lookalike project names (a taken id auto-renames with `-2`). Existing instances keep their stored ids; instances created after this change use the new names.
- Dashboard capability cards simplified — one line with Grant/Revoke, details (what it does / why it's needed / risk) collapsed behind a labeled disclosure, plain-language descriptions throughout.
- The `network_mode: host` rejection now says what to do: it requires a background project (no public URL) — enable background mode or remove the field.
- `POST /projects/{id}/start` and `/stop` answer errors as JSON (`{"error": …}`) instead of plain text.

### Fixed
- **CLI URL normalization and `ship` flow cleanup** — `dest add` and `setup` default bare server URLs to `https://`, empty server prompts are rejected, `ship` skips the port prompt for new Compose deploys and only prints "no managed URL" for background projects, and duplicate slug/login checks are shared.
- **One-shot services fail the whole start on a transient error** — a one-shot container exiting non-zero (e.g. a database that passed its healthcheck a moment before it was fully ready) now restarts once before the start is failed.
- **Demo baseline snapshots could be torn** — a failed capture left the previous seed in place and instances were still cloned from it; seeds were re-imported over existing volumes (a tar import only adds files, mixing generations); the source was skipped, or could be restarted by the waker mid-capture, because stopping trusted its recorded status; and a shared reset restored the baseline on top of a volume it had failed to remove. A capture now stops its source unconditionally — gracefully, under the project's operation lock — replaces seeds instead of overlaying them, never overlaps a clone or reset, and leaves no baseline rather than a stale one when it fails; a reset whose volume cannot be removed fails instead of restoring, and a reset or discard-edits on an agent node no longer deletes the instance's `.env` along with its volumes.
- **Demo instances fail to start or crash-loop** — a volume mounted by several services aborted the capture on a UNIQUE violation and a source without a project dir was recorded as an empty tar, so clones had no `compose.yaml`; starting a compose project without it silently launched the public service's image alone, which exited at once and was restarted on every demo poll; and a failed edit/shared clone was torn down and recreated every janitor tick. Capture now dedupes volumes and records a missing project dir as volumes-only, clones copy fresh project files in that case, a compose project without its `compose.yaml` fails with a clear error, and a failed edit/shared clone stays in `error` with its files and volumes instead of looping.
- **Copies to an agent node had no `compose.yaml` on the orchestrator** — demo instances, duplicates and imports delivered the project dir to the node only, but start and recreate of a remote compose project read `projects/<id>/compose.yaml` from the orchestrator, so every start failed with `compose.yaml not found`. The orchestrator now keeps its own copy of what it sends to a node and takes it from the node when missing, so instances created before this change start as they are.
- **Demo on an agent node** — the edit/shared URL answered "Website not found" because the node's wake handler could not find a compose project's `litebin-<id>.<service>` containers, and the shared demo was forwarded under the parent's host, so the node served the parent's own containers and re-woke it on every request — each wake resyncing routes and DNS — while readiness never passed. Demo hosts now resolve to the master on every node, the node takes the orchestrator's forwarded request to the instance's own container, the wake handler finds compose projects (sleeping ones too), and readiness is probed along the same path.
- **Auto-wake started a compose project on a node as one container** — when a request for a stopped compose project on a node reached the orchestrator (a demo parent or instance, whose hosts point at the master), its waker asked the node for the single-container start, so the public service's image came up alone and exited at once. It now uses the full start, the same one a dashboard Start makes.
- **Demo logins were refused with 403 on agent-hosted instances** — apps that validate forwarded headers against the request's `Host` rejected gatekeeper-forwarded demo traffic: `Host` is rewritten to the instance (that is what the node routes by) while `Origin` and `Referer` still carried the demo host. Forwarded demo requests now keep the header set consistent — `Origin`, `Referer` and `X-Forwarded-Host` follow the rewritten `Host` — and app cookies lose their `Domain` attribute so sessions land on the host the visitor is on instead of being silently dropped.
- **A DNS record that was already gone kept being deleted** — Cloudflare answers the delete of a missing record with code 81044, but that answer was matched on 81047, so the ledger kept the entry and every DNS sync retried the delete. The answer is now recognised and the entry dropped.
- **Orphaned transfer helpers block volume removal** — a transfer cancelled mid-flight (timeout, abort, a failed import side) left its never-started `l8b-transfer-*` helper behind, keeping the volume mounted ("volume is in use"); helpers are now removed when the transfer is dropped, leftovers are swept at startup, and volume removal clears any helper still holding the volume.
- **Container selection over-matched by name** — Docker's `name` filter is an unanchored regex, so `litebin-app.` also matched sibling ids (`litebin-app-2.web`), demo instances (`litebin-app-shared.db`) and session pool numbers (`demo-1` matching `demo-10`); stopping a source, project cleanup, full redeploys and single-service removals now match exactly and leave other projects' containers alone.
- **Stats endpoint stalls when an agent node is down** — read paths skip agents the heartbeat marked offline, stats computations are coalesced with a short cache, remote fetches run in parallel with a 10s per-call bound, and the dashboard skips a poll while the previous one is in flight.
- **Image cleanup is reference-aware** — an image digest is only removed once no remaining project on the node references it (duplicates, demo instances, and sleeping services share digests); the agent-side check now also scans stopped containers.
- **Agent wake deadlock** — concurrent retries of a failed wake could deadlock workers on the wake-lock shard and wedge the whole runtime until restart.
- **Already-online agent connection** — clicking Connect in the Add Agent modal (or calling `POST /nodes/{id}/connect`) on an agent that already came online via heartbeat now returns `200 OK` and shows a connected success state instead of failing with `node status is 'online'`.
- **Auto-wake brings stacks up in order** — services restarted on wake wait for network and health readiness before dependents start, like full starts.
- **`ship` now asks for runtime env on redeploys** — compose redeploys and the *Recreate* action offer to push a local `.env` before the deploy auto-starts on the server (single-image redeploys already asked); previously an app whose required runtime variables were skipped at first deploy failed every subsequent redeploy/recreate with a raw interpolation error and no prompt to supply them.
- **Redeploys with `--env-file` apply the env before the containers start** — fresh projects stage, push, then start.

## [0.4.30] - 2026-11-21

### Added
- **Stable-only installer at l8b.in, with per-tag URLs** — `l8b.in` now serves the installers from the latest stable release instead of `main`, so pushes to main can't ship an unreleased installer to everyone; releases attach `install.sh`/`install-windows.ps1` as assets, and any tag's installer is available at `l8b.in/<tag>` (Windows: `/<tag>/windows.ps1`).

### Fixed
- **Demo start storms behind endless "Preparing your demo…" screens** — status polls and proxy 502s could kick overlapping starts that killed each other's containers (env-snapshot mismatches triggered recreates that remove the running container, feeding more 502s and kicks). Starts are now serialized per project, kicks share the waker's 60s failure cooldown, all kick sites respect the mid-operation/auto-start guards, a missing `.env.l8bin` snapshot no longer counts as "changed", and a `running` row whose container vanished recovers immediately instead of waiting for the 60s periodic sync.
- **Demo sessions: one per visitor, not per request** — a browser's first visit fires parallel cookie-less requests that each claimed an instance (one visitor could hold 4-6 capacity slots for the full session TTL). Same-IP requests within 10s of a claim now rejoin its session.

### Added
- **Demo visitor insights** — the instances view shows each session's visitor behind an info icon (IP, browser/OS/device chips parsed from the UA with bot detection, referrer, request count, first/last activity, pages visited with the landing page tagged), unclaimed pool instances with a `prewarm` tag (draining instances excluded), and a per-IP *Traffic* section for shared demos. All visitor data is in-memory only — capped (200 sessions / 100 IPs / 30 pages), never written to the database, wiped by a restart.
- **`starting` project status** — an in-flight start is visible while containers boot instead of showing `stopped`; reaped by periodic reconciliation if a start dies.

## [0.4.29] - 2026-11-21

### Added
- **Version-pinned installs** — `L8B_VERSION=v0.x.x` (env var) installs that exact release instead of `latest` in any mode (master/agent/cli/update, bash and PowerShell): rollbacks, reproducible installs, version-matching a new agent to an existing master. The update menu labels the pinned target and skips the "latest" wording.
- The dashboard's Add Agent wizard pins the install command to the master's own version (`curl … | L8B_VERSION=v0.4.x bash -s agent`), so a new agent can't race ahead of the master it connects to (falls back to the plain command if the version can't be read).
- Installer's UFW step allows the RFC 1918 private ranges (covers every Docker address pool) to host ports 80/443 — without it, active firewalls drop same-host traffic from app containers (the NAT hairpin fix needs this path; found live on a ufw host). Agent installs open 80/443 automatically like the master.
- **Beta releases** — `cargo release beta` tags pre-releases (`v0.4.29-beta.1`) that publish as GitHub pre-releases, so stable installs never see them; the installer's update menu can install any specific version (option 2) and knows a pre-release outranks the older stable (never offers a downgrade); the dashboard's About panel shows a *pre-release* chip.
- **Apps can reach same-host services from inside deployments** — LiteBin injects `extra_hosts` (`host.docker.internal:host-gateway` plus every platform host on the master) into every project container it creates, so URLs like `https://app.<domain>` resolve to the host gateway instead of hairpinning to the host's own public IP (applies on redeploy/recreate; user-declared `extra_hosts` entries win). Escape hatch: `L8B_DISABLE_HOST_ALIASES=1`.
- **Split-horizon DNS sidecar** — `litebin-dns` (orchestrator-managed, same image, toggled in Settings → General) resolves platform names and this host's custom domains to the host gateway inside project containers, fixing app→app and custom-domain calls; CDN/WAF-fronted domains stay external automatically. Master zones are wildcards in `master_proxy`, per-node exact names in `cloudflare_dns` (pushed over the agent API, persisted locally); per-container `dns:` is health-gated. Agent opt-out: `L8B_DISABLE_SPLIT_DNS=1`. Docs: [domains](docs/topics/domains.md#reaching-same-host-services-from-inside-a-deployment).
- **Sidecar lifecycle hardened** — LiteBin-managed sidecars (backup, dns) run under the `litebin-sidecars` compose project, so `docker compose down` / `--remove-orphans` never removes them; sidecars are recreated on drift (image, cmd, env, ports, labels, memory) and pulled from a registry only when absent locally.
- Host port 53 is reserved (rejected for app `ports:` remaps even with raw ports enabled) — it backs the split-DNS sidecar's bridge-IP publish.

### Changed
- **Installer downloads fail closed** — every release asset (binaries, dashboard bundle) downloads to a temp file, gets SHA-256 verified against the release's `checksums.txt`, and only then moves into place: a failed or tampered download can no longer clobber the working binary, and a missing checksum file or entry aborts the install instead of silently continuing unverified. The Windows installer's local-fallback downloads (orchestrator, dashboard) are verified the same way.
- **Base images digest-pinned** — the generated Dockerfiles and compose pin `debian:trixie-slim` and `caddy:2.11.2-alpine` by `@sha256:` digest, so a re-pointed upstream tag can no longer inject code into builds (override with `DEBIAN_IMAGE`/`CADDY_IMAGE`; bump tag and digest together when refreshing bases). Existing installs see this as a one-line compose diff on their next update.

### Fixed
- Regression from the installer cleanup: fresh hosts exited silently — the install-dir detectors returned non-zero when nothing was found, tripping `set -e` before the menu printed; they now return empty.
- The platform apex assigned to a project as a custom domain no longer serves the "up and running" landing page while that project is stopped (e.g. in the stop→route-sync window) — the waker now resolves the claim like any other custom domain (wake/auto-start or the offline page).
- **Agent updates verify a real restart** — the post-update check now also confirms the container was recreated, not merely running, so a stale pre-update container can no longer pass as "updated".
- **Agent port re-detection** — on hosts where `docker port` lists the IPv6 mapping first, the published-port parse came up empty and the agent was silently republished on the default 5083 after a cert or version update; any ordering now parses.
- Updates no longer crash on installs missing a `.version` file — `unknown` couldn't be version-compared; it now reads as `v0.0.0`.
- Custom-domain input now normalizes pasted URLs (strips scheme, path, port, trailing dots) before saving and in the DNS-hint preview, instead of showing them raw and failing validation.

## [0.4.28] - 2026-11-15

### Changed
- **l8bin-action updated to v1** (floating tag).

## [0.4.27] - 2026-11-15

### Added
- **Settings → About** — shows the running LiteBin version and the latest release (checked server-side against GitHub, cached one hour) with an *Up to date* / *Update available* badge, per-OS upgrade commands with copy buttons and staged-restart notes, and the repository card (source URL, star on GitHub, feature-request link to issues). Backed by the new `GET /version/latest` endpoint.
- **Node filter in the dashboard** — when more than one node is connected, a dropdown next to the search box (default *All nodes*) shows only the projects running on the selected node; composes with the status filters and search.

### Changed
- **Repo-wide pre-commit hooks** — `scripts/dev-setup.sh` (run once per clone) enables a shared hook that checks only the staged files: rustfmt auto-fixes changed Rust files, clippy runs when Rust files or cargo manifests change, and biome auto-fixes changed dashboard files; replaces the dashboard-only `simple-git-hooks` setup that never installed.

## [0.4.26] - 2026-11-13

### Added
- **Demo mode (shared)** — enable per project from Settings → General to turn the app's URL into a public demo that resets on a schedule (default daily, configurable) or via *Reset now*.
- **Demo mode (session)** — every visitor gets a private instance of the app with fresh data for a fixed TTL (default 15 min); instances come from a pre-warmed pool, spawn on demand, and are deleted at expiry; at capacity visitors get a wait page that retries automatically.
- **Demo edit instance** — a private copy for preparing demo data (opened from the Demo popover); *Recapture* freezes its state as the baseline every demo starts from. Shared mode serves visitors from its own shared instance — the project itself stays a pure, stoppable template.
- **Demo bottom bar** — operator-defined text (HTML allowed, e.g. links) with a session countdown or the next reset time, injected into demo pages.
- Demo instances view — the users icon on demo cards lists the edit/shared instances (stop/start) and live sessions (running time, time left, end session).
- **Demo baseline** — *Capture as demo baseline* freezes the running app's volumes and files; resets restore that state instead of wiping to clean (remove the baseline to revert to clean resets).
- **Demo popover** — while demo mode is on, the Sleep button becomes the Demo popover (mode, reset interval, banner text, baseline actions) and the card's Auto-stop/Auto-start chips become demo chips.
- Demo traffic routes through the master's gatekeeper (demo hosts and instance hosts re-route to the orchestrator; direct instance links bounce to the demo host). In Cloudflare mode, demo host records point at the master.
- Demo API: `GET/PUT /projects/{id}/demo`, `POST …/demo/reset`, `POST/DELETE …/demo/baseline`, `GET …/demo/sessions`, `DELETE …/demo/sessions/{sid}`.
- Demo janitor runs the scheduled resets, expires sessions, and keeps the pre-warm pool topped up.
- `N demos` filter chip in the dashboard stats bar; demo instance containers group under their parent in Docker.

### Changed
- Exports can skip uploaded images (`include_images`) for metadata-only re-homes — the target node must already have the image; import refuses (local target) or warns (agent target) when an unbundled image is missing there.

### Fixed
- Installer fails fast with the `usermod`/re-login remedy when the user can't reach the Docker socket, instead of running the whole install and dying at `docker compose up` with a misleading full-disk hint.
- **Demo pool never filled / instances spawned unbounded** — a NULL `shared_instance_id` poisoned the capacity SQL (`NOT IN` with NULL never matches), so prewarm spawned a new clone every tick and claims never reused instances; the same NULL trap is guarded in all pool queries.
- **Hung demo clones** — concurrent baseline restores could deadlock the Docker streams; clones are serialized per parent, restores carry a 3-minute cap, and stuck `importing` instances are reaped after 10 minutes.
- **Expired sessions could linger with running instances** — teardown is retried each tick; session rows whose instance vanished are dropped (FK cascades are now enforced on every connection).
- **Proxy followed app redirects** — 3xx responses reach the browser verbatim (an app's `/ → /admin` redirect was served as the final page, breaking its SPA).
- **Shared-demo wake ping-pong** — the status endpoint probes the app before reporting ready; the wait page shows real slot state instead of a leaked instance count.
- Switching to personal demos removes the shared instance (recreated on switch-back); deleting a demo-enabled project tears down its whole demo first; disabling demo returns instantly (cleanup runs in the background).
- Recycled demo instance names could collide with a not-yet-removed container — the stale container is cleared and the start retried.
- A sudo run that installs Docker adds the invoking user to the `docker` group (get.docker.com adds nobody) and asks whether to continue as root (`/opt/litebin`) or exit to re-run as that user (`~/litebin`); `L8B_YES=1` continues as root.
- Non-root users without Docker get the docker-first path (keeps `~/litebin`) spelled out alongside the sudo path (`/opt/litebin`, root for updates).
- Docker/hardening notices print once per run — install flows that redirect to update flows (already-running install) printed them twice.
- Restarting (update, staged-restart, install start) force-recreates the stack — the consent prompt says restart, and a no-op `compose up` could previously fail verification with a false "Orchestrator was not recreated" (e.g. after an install finished manually, leaving no `.version`).

## [0.4.25] - 2026-11-04

### Fixed
- **No more stray `l8b-du-*` containers** — the busybox probes used to measure Docker volume sizes were never cleaned up; each probe now removes itself and reaps leftovers from earlier runs.

### Changed
- **DNS sync never silently overwrites unknown records** — a record pointing at an IP LiteBin does not know (master/node) is skipped by automatic syncs and surfaced on the *Sync DNS* button, where *Re-point anyway* confirms the overwrite. The preflight plan shows conflicts separately.

## [0.4.24] - 2026-11-04

### Added
- Installer: `curl -fsSL https://l8b.in | sudo bash -s set-domain sslip` switches a server to its sslip.io domain without the dashboard (auto-detects the IP).

### Changed
- The platform-domain apex serves a default landing page (bundled with the orchestrator, sslip hosts show the IP); a project claiming the apex as a custom domain overrides it.

## [0.4.23] - 2026-11-03

### Fixed
- Removing Cloudflare left a stale *Remove Cloudflare* button until reload.
- Cloudflare sync/validate failures return one clear message instead of a raw 500 error.
- Settings section nav wraps instead of overflowing on small screens.

### Changed
- Removing Cloudflare asks for confirmation; the API token field is masked in the change-domain modal.
- Saving Cloudflare routing mode requires an API token and Zone ID.
- Disabled buttons show a blocked cursor.

## [0.4.22] - 2026-11-03

### Fixed
- **Zone-aware Cloudflare DNS sync** — custom-domain records in other zones of the account are now compared and re-pointed in their own zone (previously re-created or errored every pass); custom domains outside the accessible account are skipped, and sync counts split `re-pointed` from `unchanged`.
- **Sync DNS runs regardless of routing mode** — previously a silent no-op in master-proxy mode.
- DNS records point at the `dns_target` setting when set (previously always the PUBLIC_IP env/detected IP).

### Added
- **Staged domain change** — the new domain is staged in Caddy and verified reachable (cert issued) before anything persists; the old domain keeps serving for a 24h grace window afterwards and is retired automatically (or via *Retire now*). Apply accepts routing mode and Cloudflare credentials alongside the domain.
- DNS records are never auto-deleted: retiring a previous domain only drops its routes. Removing Cloudflare offers *Disconnect* (records kept) and *Disconnect + delete records*.
- Domain-change flow fixes — the previous domain stays reachable during its grace window; the modal gains re-checkable preflight, a single DNS check, and the checklist on the success view.
- Domain preflight returns structured checks, the resolved public IP (detecting it when unknown), and — in Cloudflare mode — a per-record preview of what a sync would create/re-point.
- Change-domain wizard: routing mode + Cloudflare credentials (or a master-proxy DNS record checklist) chosen in the flow, a one-click temporary sslip.io fallback, and a *Retire now* button for the previous domain.
- CLI: `l8b platform domain sslip` switches to the server's temporary sslip.io domain; `set` gains `--mode/--cf-token/--cf-zone`; `show` reports the retained previous domain.

## [0.4.21] - 2026-11-02

### Fixed
- **Raw host ports on the public service** — explicit `HOST:CONTAINER` mappings on the routed service were silently dropped; they now publish alongside the Caddy route, and an in-use host port fails at start with the actionable message.

## [0.4.20] - 2026-10-29

### Fixed
- **Capabilities travel with the project** — export bundles carry granted capability ids (docker-observe, host-network, raw-ports) and import/duplicate restore them. Duplicate/migrate/import warn about raw ports informationally; an actual port collision surfaces at start with the actionable error.
- Duplicate/migrate/import show a live progress modal ending in a summary (final project id, URL, carried warnings, error tail on failure) instead of a start toast; closing mid-run keeps the operation going with a toast pointing at the project card.
- **Transfers skip absolute bind mounts** — a compose-declared absolute path (e.g. `/app/projects/…`) stored as a volume name crashed export/duplicate/migrate with "Docker responded with status code 301" (the daemon redirects the malformed volume-inspect path). Only Docker volumes ride the volume pass; relative binds travel inside the project-dir tar. Absolute binds stay on their server — export/duplicate/migrate now warn ("their data stays on this server; copy the paths manually if needed"), like anonymous-volume warnings.
- **Registry images pull when starting on the master node** — starts only pulled when a project was first deployed after staging, so a registry-image project started on a fresh node failed with "No such image". Starts now pull missing images for services without containers; images already present are a cheap local check. Agent nodes already did this.
- Export bundle downloads start immediately — the browser's native download handles them instead of buffering the whole file first.
- Bundles in the imports folder can be deleted from Settings → Export / Import (`DELETE /imports/{file}`), matching the exports table.
- **Cloudflare DNS records follow node changes** — sync skipped any record whose name already existed without comparing the IP, so migrating a project to a node with a different IP left its subdomain pointing at the old node. Existing records with a drifted IP are now re-pointed.

## [0.4.19] - 2026-10-29

### Fixed
- Declining the updater's docker-compose.yml diff now continues the update with the current file (warned) instead of exiting; declining previously aborted the whole update.
- **Bundle imports restore uploaded images** — images/ entries are matched against the manifest's file list and loaded on the target node.
- **Image references resolve on the loading daemon** — image stores address the same image differently (manifest vs config digest), so duplicate/migrate/import record the reference the target daemon reports after an uploaded-image load, keeping container creation resolvable across daemons.

## [0.4.18] - 2026-10-29

### Added
- **`l8b ship` defaults to the `l8b.toml` project** — offered as the preselected "Deploy to" choice (noted when missing on the server); successful ships now also write `l8b.toml`, so the first ship binds the repo.

- **IPv6-ready networking** — deploys, wakes, the dashboard proxy and Caddy sync now work on Docker networks with IPv6 enabled (names resolve AAAA-first there; litebin's dials fall back between address families, listeners bind dual-stack, readiness accepts either family). IPv4-only hosts are unaffected — binds fall back to `0.0.0.0` when the kernel has no IPv6. New FAQ guide covers IPv6-only VPSes (DNS64, Docker IPv6, domains).
### Fixed
- Wake-on-visit 404'd instead of waking when the request's host header carried a port (`app.localhost:8080`).

## [0.4.17] - 2026-10-28

### Fixed
- **Project files (incl. `.env`) now arrive on duplicate/migrate/import targets** — the project-dir tar extracted into the discarded helper container instead of the projects mount, so copies silently started with no project files.

## [0.4.16] - 2026-10-28

### Fixed
- **Anonymous volumes are now visible and warned about** — compose mounts without a name (and image-declared `VOLUME`s) are ephemeral: their data isn't carried by duplicate/migrate/export and is lost when a container is recreated. LiteBin keeps that standard behavior but no longer hides it: the disk tooltip shows an `ephemeral: X GB (not carried by transfers)` breakdown, and duplicate/migrate/export warn when a project has anonymous mounts ("name them in compose to persist"). Sizes are measured on master and agents (10-min cache) and counted in the project's disk total.
- **Transfers no longer break on relative binds** — the separate volume pass passed scoped bind names (`projects/{id}/…`) to Docker as volume names, which 404s: export/import of bind-backed projects (the default for compose mounts) failed outright, and duplicate/migrate logged skip-warnings (harmless — the data rides along in the project-dir tar). Binds are now excluded from the separate volume pass; bind data continues to travel inside the project-dir tar, and the du-based disk usage resolves binds to host paths separately.
- Cross-architecture duplication of uploaded (`sha256:`) images is rejected like migration, instead of warned — the copy could never start. Registry refs still duplicate cross-arch with the multi-arch warning, and the dashboard disables such targets.
- **Bind-backed project data now counts toward disk usage** — the new disk figures measured named Docker volumes only, so projects storing data in relative binds (`projects/{id}/…` — the default for compose volume mounts) showed `data: ~0`. Binds are now `du`'d the same way: the master mounts the host path directly, and agents resolve `projects/…` names against their own host projects dir. The agent usage endpoint rejects absolute paths, so it cannot be used to measure arbitrary host directories.
- Stopped projects on agent nodes now report disk usage instead of "—" (they were skipped in the non-running stats path).

## [0.4.15] - 2026-10-27

### Fixed
- **Project disk usage now shows real data** — the per-service disk figure on project cards counted only the container's filesystem (image layers), which is wrong for any volume-backed app; it now reports the project total (named volumes via `du` + container filesystem incl. image layers), with a `data_gb` breakdown (volumes + writable layer) so the disk tile's tooltip shows `image: X | data: Y`. Samples cached 10 minutes on master and agents; `/projects/{id}/disk-usage` reports the same total.
- CPU % no longer dips negative when a container restarts mid-sampling (counter reset vs the cached previous sample).
### Added
- **Project export bundles** — `POST /projects/{id}/export` writes a self-contained `{id}-{date}.l8b.tar.gz` (manifest + project files + volumes + uploaded images) into the server's `exports/` folder, host-bind mounted next to `projects/`. `GET /exports` lists, `GET /exports/{file}` downloads, `DELETE` removes, `GET /exports/jobs/{id}` polls the job. Doubles as a cold full-project backup; `.env` rides along unless excluded at export — the bundle is a secret.
- **Import bundles — move projects between masters** — `POST /imports` recreates a bundled project on any master: from the `imports/` folder (scp a bundle in and import via plain API, no dashboard needed) or a streamed upload (`POST /imports/upload`, `GET /imports` lists waiting bundles). Optional new id — taken ids get a `-2` suffix — and everything derived from the id (volumes, network, containers, subdomain) re-scales automatically; the archive keeps the original id, so one bundle imports repeatedly under different ids. Cross-arch bundles with uploaded images are rejected; registry refs pull fresh. Custom domain and path/alias routes carry over (claimed on import unless another project already holds them); deploy tokens and GitHub links stay behind.
- **Settings → Export / Import panel** — bulk export with a project picker (sequential, per-project progress) and the exports-folder table with download, copy-server-path (the real host path, resolved from the container's own bind mounts), and delete; import from the folder or an upload with id/node/toggles. Project settings gains a **Tools** section (Duplicate / Export / Migrate) replacing the separate action blocks.
- **Project duplication — staging copies without touching the original** — `POST /projects/{id}/duplicate` copies a project under a new id (default `{id}-copy`, auto-suffix on collision) to the same or another node: files, volumes, uploaded images, and optionally `.env`, then starts both side by side (fresh volumes/network/subdomain; port-pinned projects warn). Shares the new copy engine with export/import; node-to-node migration is unchanged.
- `exporting` project status (source stops briefly for a consistent snapshot; settles to `stopped` on restart if the master reboots mid-export).
## [0.4.14] - 2026-10-26

### Fixed
- `l8b ship` with several stored logins now offers a pick list of logged-in servers (plus "Add a new server…") instead of a free-text Server URL prompt.
- Fix www→bare redirect in master-proxy mode emitting `https://host}` — the `{uri}` placeholder was double-escaped there.
- Deploy output (`l8b ship`, `l8b deploy`, MCP `deploy`) shows the project's custom domain when one is set, matching `l8b status`, instead of always the managed subdomain.
- **Docs no longer serve stale after a redeploy** — guide markdown, `openapi.json` and `llms*.txt` now carry `Cache-Control: no-cache` (and the docs SPA fetches with revalidation), so browsers revalidate instead of serving heuristic-cached pre-deploy docs; hashed JS/CSS keep normal caching.
- **Docs guides load again** — sidebar anchors synced to the deployed file names.

### Changed
- Custom-domain DNS instructions in project settings now list the record for the redirected variant too (www or non-www), with the redirect direction marked.
- Custom domains: `www.` is no longer stripped on entry — entering `www.domain.com` makes www canonical (bare 301s to www); entering the bare domain keeps bare canonical.
- Deploy API responses now carry the raw `custom_domain` fact alongside `url`, and `url` is resolved (custom domain when set, else the managed subdomain); the CLI reads it from the response and only falls back to a project lookup on older servers.

### Added
- **Project migration across nodes** — `POST /projects/{id}/migrate` moves a project to another node: stop → stream project files, volumes, and uploaded images to the target → restart there (registry images pull natively with the distributed registry state) → clean up the source. Cross-architecture migrations of uploaded (`sha256:`) images are rejected with a redeploy hint; registry-ref cross-arch is allowed with a warning. Works local↔agent, agent↔agent, agent↔local. The `migrating` status is excluded from reconciliation (the migrate endpoint owns the full lifecycle).
- **Managed image registries — credentials, mirrors, and defaults** — registries are configured in Dashboard → Settings → Registries instead of a single env var: seeded built-ins (Docker Hub, ghcr.io) plus user-added private registries, with credentials entered as username/password (encoding is internal) and resolved per image reference so one compose file can mix registries. Each registry has an ordered mirror list with per-mirror credentials (a private zot mirror can front public Docker Hub), tried before the registry itself with the registry as the final fallback — Docker Hub ships with none; Google's `mirror.gcr.io` is one click away. A starred default registry resolves image names without a registry host (`nginx:alpine`). Agents receive the full registry state inside every deploy request over mTLS and never persist it; pulls land under the winning source's reference while the project keeps your original name. Per-registry `GET /v2/` connectivity/credential test; `LITEBIN_REGISTRY_URL`/`LITEBIN_REGISTRY_AUTH` and the `~/.docker/config.json` fallback are removed. Node `protocol_version` is cached in the DB (survives master restarts). Docs: [registries guide](docs/topics/registries.md) + FAQ entries.
- FAQ: custom domains & www — canonical choice, redirect behavior, and DNS records for both variants.

## [0.4.13] - 2026-10-21

### Fixed
- **Every outbound HTTP call is now time-bounded** — Caddy admin, Cloudflare, GitHub and all agent API calls carry per-operation timeouts (previously unbounded or a blanket 30 minutes); a wedged Caddy, node, or third-party API can no longer hang visitor requests or stall route sync, the janitor, or the dashboard.
- **Handler panics answer a logged 500 instead of dropping the connection** — panic containment on the orchestrator and agent routers, CORS-correct for browser clients.
- **DB errors no longer answer 404** — a database hiccup during settings updates or domain-alias resolution returns 500 instead of "not found" (visitor path included).
- **Restores no longer half-apply on WAL failure** — if the WAL can't be moved into place, the whole swap rolls back instead of silently opening a mismatched database.
- **Projects can no longer strand in "stopping"** — a panic in the background stop task marks the project errored instead of leaving it stopping forever.
- **Custom domains are strictly validated** — wildcards (`*`, `*.example.com`) and malformed hostnames are rejected at deploy and in settings, so a stored value can't install a wildcard route that shadows other apps or the dashboard.
- **Pairing no longer gates approval detection on a keypress** — the device-pairing flow in `ship`/`login` blocked on "Press ENTER to open the browser" before it started polling, so a user who had copied the link and approved manually still had to press ENTER. It now asks up front how to open the URL (browser by default, or "I'll copy the link myself") and starts polling immediately after the choice.
- Implicit logins now offer both auth methods — `ship`, `init`, and `setup` went straight to dashboard pairing when you weren't logged in; they now show the same chooser as `l8b login` (pairing recommended, or username/password).
- `l8b init` no longer logs in at all — it only writes `l8b.toml`; picking or entering a server just records it, and auth happens on first use. `ship` pairs directly against the repo's bound server when no credential exists (no URL re-typing).
- **Project-scoped tokens ship straight to their project** — `l8b ship` offered "New project / Existing project" even when the credential was a deploy token bound to one project (which also can't list all projects, so the menu was useless). Ship now detects the binding via `/whoami`, shows the bound project, and offers the same action menu filtered to the token's scope (manage tokens get Redeploy/Recreate/Start/Stop; Delete needs admin scope — and deleting now works with an admin token, not just a dashboard login).
- **Wrong-port deploys no longer ship silently** — GitHub link workflows hardcoded `port: '3000'` when no port was set, which broke every app that doesn't listen on 3000 (an nginx:80 site deployed green and then 503-looped forever). The generated workflow now omits the port when unset, the action passes `--port` only when provided, and `l8b deploy` detects the port from the Dockerfile's `EXPOSE` instead of injecting 3000 (a stored port still wins on redeploys; port-less web deploys now fail fast with a hint). The link form prefills the port from the repo's Dockerfile.
- **Deploys verify the app actually answers** — after the container starts, a 30s readiness probe dials `container:port`; on failure the project goes to Error (CLI exits non-zero → red GitHub run) with a "wrong app port?" deploy log, and the container stays up for inspection. Remote agents' existing readiness verdict (`ready`) is honored instead of discarded.
- **Project settings can change the app port** — the settings PATCH now accepts `port`, updating the project row, the public service row, and Caddy routes; the dashboard App settings popover actually sends it (the field was editable but dead) and uses a text input so clearing never snaps a value back.
- **Waker flags port mismatches** — a running single-service project whose proxy 502s gets checked against the container's declared ports and surfaces a "port mismatch" hint on the project card (local nodes; heuristic — the post-deploy probe is the ground truth).
- "Deploy from GitHub" shows a connect prompt when GitHub isn't configured, instead of a dead repo browser.
- Footer is visible without scrolling on short pages; scrollbar always reserved so layouts don't shift.
- Home data fetches once on load — `useIntervalWhileVisible` double-fired on mount and `useHomeData`'s effect added a third copy of the projects/stats burst.

### Changed
- Generated workflows now use `l8bin-action@v0.2.1`, which supports the port-less deploy input.

## [0.4.12] - 2026-10-20

### Fixed
- **`/__l8b_wake_wait` is now always answered by the waker** — a global path route in every Caddy config (master + agent, all modes) sits ahead of app routes, so the poll endpoint returns `200 {"status":"ready"}` instead of falling through to the running app's 404. Apps no longer see poll traffic, and manual visits get a meaningful response.
- **Multi-service wakes wait for every service, and waker proxies honor path routes** — the readiness probe only checked the public service, so a fast-starting front container declared the app ready while its API service was still booting, and `/api/*` requests got the front container's 404 instead of the 503 starting response. The probe now waits for all port-bearing services, and waker-side proxying on both master and agent routes by custom path routes (exact and `/*` glob, longest match — Caddy semantics) before falling back to the public service; agents receive the routes via the project-meta push.

## [0.4.11] - 2026-10-20

### Fixed
- **A node offline at master boot no longer stays offline forever** — the node client pool was built once at startup from online nodes, so a node that was offline at boot failed every heartbeat without ever dialing. The heartbeat now rebuilds pool entries lazily.
- **Node health checks fail fast and failing nodes back off** — heartbeat health/register calls now carry the same 10s timeout as the other agent pushes, and a failing node is probed at exponentially increasing intervals (30s → 15m cap) instead of every interval forever. Offline nodes get a **Recheck** button in the dashboard (same flow as Connect) that probes immediately — no loops.

## [0.4.10] - 2026-10-19

### Fixed
- **Visiting an app during a stop no longer shows a raw 502** — agent running routes now fall back to the wake handler on 502/503/504 (like master routes always did), and the wakers convert post-wake proxy failures to the waiting page instead of a bare error.
- **Agent can no longer wedge on a stalled state-file write** — project-meta saves held a read lock across the disk write; one stalled write starved every reader and left the agent unresponsive (seen twice after the 0.4.9 update). Locks are now released before writes.
- **An unreachable node no longer wedges the master at startup** — the initial route sync ran inline before the HTTP server bound, and its agent pushes inherited the node client's 30-minute timeout, so one dead node could hold the dashboard hostage. The sync now runs in the background (Caddy keeps its last config meanwhile), agent caddy/meta pushes carry a 10s timeout, and each push is logged so wedge points are visible.

## [0.4.9] - 2026-10-19

### Added
- **Held wake requests** — visits to sleeping apps hold the request (`WAKE_HOLD_SECS`, default 2s) instead of a 1s refresh loop: fast wakes serve the real response in one request (documents and assets alike), slower ones get a no-refresh waiting page that long-polls and reloads once, subresources hold up to 30s so cached-HTML revisits render styled, API clients get `503 + Retry-After` after the hold. Local and remote projects alike.
- **Redesigned waker pages** — all six visitor states rebuilt around the litebin mark (animated bars, perceived progress, state storytelling), platform- and id-free copy with the real state in `console.info('[l8bin] …')`; each page is a ~6KB self-contained document, and every transient page answers `503 + Retry-After` (not-found `404`) so fetchers never cache it as content.
- Wake fast path no longer pays `start_services`' trailing 2s Docker-DNS sleep — the readiness probe is the precise version of that wait; fast wakes serve in ~0.6s.
- **Remote-agent one-request wakes** — held requests proxy through the agent's Caddy (master Caddy's transport: CA TLS, SNI `agent`, original Host header); running-but-unrouted remotes are served directly for every client class.
- **Readiness probe semantics** — probes up to 60s after start, crashing containers fail fast (~2s liveness checks); not-ready fails the wake but never stops the container, so later requests serve once the app boots. Remote wakes inherit this via a `ready` flag in agent start/recreate responses (absent on older agents = ready).

### Changed
- Offline projects (auto-start disabled) no longer send `Retry-After: 5` with their 503 — the app is down until re-enabled, and a 5s retry promise was false.
- Post-install/update "Manage" hint now follows only the orchestrator with a bounded backlog (`docker compose logs -f --tail 100 orchestrator`) instead of all services, so caddy access logs don't flood the terminal.
- Installer banner now shows the version on its own line: `LiteBin Installer` / `Latest LiteBin Version: v0.4.8`.

### Fixed
- `install.sh --help` crashed with "local: can only be used in a function" before printing usage.
- The CLI now resolves `.localhost` hostnames to loopback itself (RFC 6761), so `l8b login --server http://l8bin.localhost` works against a local stack on every OS (Windows and plain-glibc Linux resolvers ignore the rule; macOS/systemd-resolved and browsers honor it).

## [0.4.8] - 2026-10-17

### Added
- Windows installer: `update` mode — update to latest or a specific version, with database backup and staged restart.
- Windows installer: interactive menu on a bare run (master / CLI / update) like install.sh.

### Changed
- Windows installer: single domain prompt like install.sh (Enter = localhost). Local installs keep plain-HTTP access — `http://<sub>.localhost` via Caddy plus the direct `http://localhost:5080` fallback; real domains auto-TLS.

### Fixed
- API endpoints now also answer under a stripped `/api/` prefix (`/api/auth/login` ≡ `/auth/login`); unknown `/api/*` paths and non-GET dashboard-host misses return JSON 404s instead of the SPA (`200 index.html`) or nginx's raw 405, and the dashboard nginx no longer advertises its version.
- Railpack build failures under `--json`/MCP now include the build log tail and diagnosed hints for common pnpm failures (blocked build scripts, settings-only `pnpm-workspace.yaml`).
- Updating to a specific version failed with "Release not found" — fixed; the version prompt now accepts both `0.4.7` and `v0.4.7`.
- Windows installer brought to parity with install.sh: jemalloc memory env, resource protections, log rotation caps, checksum-verified downloads, `.env` preserved on re-run.
- Windows installer generated Caddyfiles with empty site addresses (`{}.{} ` instead of `{$DASHBOARD_SUBDOMAIN}.{$DOMAIN}`) — subdomain routing never worked from a Windows install.
- Spurious docker resource-protection warning when running install.sh in Git Bash on Windows.

## [0.4.7] - 2026-10-16

### Added
- **Docker daemon + sshd protection** — the installer now applies CPU/memory protection to docker.service, containerd.service, and sshd on install and update (live, no restarts). Fixes the measured failure where a memory-churn app fleet starves the daemon and every dashboard action (deploy/stop/delete) hangs indefinitely: with it, the same storm leaves actions at 2–13s and cleanup of 28 apps completes in 34s.
- **Stress-test suite** ([test-apps/resource-stress/](test-apps/resource-stress/README.md)) — the resource-protection results are now replicable: memory/CPU fleet ramps, timed management-action trials, k6 percentile measurement, an external observer, and a report generator. [RESULTS.md](test-apps/resource-stress/RESULTS.md) holds the full campaign findings, including the ~1×RAM swap recommendation.
- **Resource protection — the platform survives app overload by design** ([docs/architecture/resource-protection.md](docs/architecture/resource-protection.md)): stack containers (orchestrator, dashboard, caddy, agent, agent-caddy) get OOM kill-order priority, a guaranteed CPU share under saturation, and memory floors — apps always die first, the dashboard stays usable under load. Existing installs pick them up through the normal update flow.
- **Backup sidecars are hard-capped** (256 MB / 0.5 CPU) so a LiteBin-owned backup job can never sink the host.

### Changed
- Docs made consistent; fixed API reference templating issues.
- Docs reorganized into folders (reference/architecture/topics/guides/dev); roadmap statuses refreshed; waker+janitor merged into one scale-to-zero doc.
- **Undo last restore** — every restore checkpoints the live WAL and keeps the replaced database as `litebin.db.pre-restore`; "Undo last restore" (Restore section, shown only when one exists) stages it back through the same boot swap, so undoing again flips back and forth (`POST /backup/revert-restore`, `l8b backup revert`).
- **Manual backup — snapshot the live database anytime** — a `VACUUM INTO` snapshot (consistent, lock-free in WAL mode) into `backups/points/`, so it restores even after a destination switch, with backup disabled, or with no sidecar. Dashboard: "Manual backup" button in the status header (name defaults to the current date-time, asked in a modal); backups are listed under Restore with size, restore, and delete (`POST /backup/restore-point`, `l8b backup restore --point <id>`); deleting removes the snapshot.
- **R2/S3 is the primary backup destination; local becomes a secondary daily copy** — litestream ≥0.5 allows a single replica per database, so configuring R2/S3 points the sidecar at it (continuous, point-in-time restore) and the server keeps a dated local snapshot restored from R2/S3 daily (30 retained; a snapshot that can't be taken is the "destination may be broken" alarm, surfaced as a stale local-daily in Settings → Backup and `l8b backup status`). Without R2/S3, local continuous backup is unchanged. The normal Restore always prefers R2/S3; local snapshots restore via an explicit bypass option (dashboard "Restore locally", `l8b backup restore --from-local YYYY-MM-DD`). Destinations show primary/secondary + continuous/daily badges, provider chip (R2/S3, URL on hover), and file/size/coverage stats for both.
- Backup sidecar container renamed to `litebin-backup`.
- Backup docs moved out of planning into `docs/backup.md` with the current model (roadmap/disaster-recovery updated, `llms.txt` gains backup instructions).
- `BackupPanel.tsx` (1260 lines) split into focused components under `dashboard/src/components/settings/backup/` — no behavior change.

### Fixed
- **Containers orphaned when a delete races an in-flight deploy** — deploys now abort if the project was deleted mid-flight, and the janitor reaps `litebin-` containers with no project left.
- **Configuring an S3/R2 destination crash-looped the sidecar** — litestream 0.5 rejects multiple replicas per database ("multiple replicas on a single database are no longer supported"); the sidecar now runs the single-replica config above and the stale local LTX store is cleared on switch.
- The Litestream backup sidecar now carries the platform's compose labels, so Docker Desktop groups it with the other litebin containers instead of listing it loose.
- **Restores self-heal after the swap** — the orchestrator REINDEXes and quick-checks the database at boot after applying a restore; litestream 0.5.17 point-in-time restores can carry stale PK index pages (upstream #1164, repro'd on 0.5.17; REINDEX fully repairs).
- The restore picker states its semantics (latest state at or before the chosen time) and shows the resolved moment when the chosen time is newer than the last write (e.g. after a disable gap).
- **Destination health indicator** — sidecar ERROR lines mark the destination failing in real time (shown as "not working · failing since <time>" in the banner, on the destination card, and in `l8b backup status`); litestream's own success lines clear it on recovery, and a 15-minute probe verifies quietly-broken destinations. The banner shows capture recency (Last write) and coverage; no invented sync timestamps.
- **Saving an R2/S3 destination is validated first** — credentials and reachability are probed via the sidecar before anything is saved (typos surface immediately instead of in logs), and if the prefix already holds backup files you're told and asked to continue (a new backup runs alongside; old files are never touched). Pure credential rotations on the same bucket/prefix now resume the existing store instead of resetting it.
- **First deploy to an agent node failed with "No such image"** — the upload broker assumed the master when no node was sent, while the deploy could be scheduled to an agent. The broker now resolves the node as the deploy will and returns it; the CLI echoes it in the deploy request.
- **Node placement is now deliberate** — a deploy with no node choice lands on the master; the least-loaded scheduler runs only when asked for via `node_id: "auto"` (the dashboard's "Automatic" option, or `l8b deploy --node auto`).

## [0.4.6] - 2026-10-11

### Fixed
- **Orchestrator and agent RSS no longer sits at the allocation high-water mark** — jemalloc now runs with `narenas:2` and a 1s dirty decay (`_RJEM_MALLOC_CONF` baked into both the installer-generated and source Dockerfiles, override per host); a 9-project master drops from 77MB to 34MB idle. Methodology and per-host numbers: [docs/memory-footprint.md](docs/dev/memory-footprint.md).

## [0.4.5] - 2026-10-11

### Added
- **GitHub connect & deploy-from-repo** — Settings → GitHub connects your own private GitHub App (one-click prefilled creation via the manifest flow — no GitHub review, owned by your account) or a personal access token, then Deploy → GitHub repo lists your repos: pick one, choose branch and subfolder, and LiteBin commits the deploy workflow into the repo and writes the `L8B_SERVER`/token secrets itself — nothing to wire by hand. Build and deploy run on GitHub-hosted runners through the existing `l8b` pipeline; the project card shows a GitHub status icon with run history, Deploy now, auto-deploy toggle, token rotation, and unlink. Existing projects link a repo from the card's settings instead of the deploy dialog, which only creates new projects.
- **Multiple GitHub accounts** — private apps only install on their owning account, so LiteBin keeps one connection per app (or PAT); connections coexist with independent installations, per-account repo lists, and per-connection disconnect. Installations stay in sync by polling and webhook — uninstalling on GitHub flips the card back to "install" automatically.
- **Auto-deploy on push, scoped to the folder** — only changes inside the linked folder trigger a deploy (`paths: [<folder>/**]`; root links ignore just the workflow file itself). Each project gets its own workflow file and `L8B_TOKEN_<PROJECT>` secret (`L8B_SERVER` shared, removed when the last linked project unlinks), so several projects can deploy from one monorepo without cancelling or overwriting each other. Unchanged re-links skip no-op commits.
- **Platform backup (SQLite) via Litestream** — opt-in from Settings → Backup or `l8b backup enable` (admin). The orchestrator pulls `litestream/litestream:0.5.17` and manages the sidecar container directly over the Docker API, sharing the `orchestrator-data` volume — no compose/installer changes, 0 RAM when disabled. Local file replica always; optional S3/R2 as an additional destination (`l8b backup add-s3`); point-in-time `l8b backup restore` stages the snapshot and restarts the orchestrator to swap it in (previous db kept as `litebin.db.pre-restore`). `litestream.yml` is generated from DB settings at boot, so updates never clobber it.
- **Named restore points** — bookmark the current backup state with a name (e.g. "before migration") from Settings → Backup, then restore to it by name instead of remembering a timestamp (`POST /backup/points`; listed by `l8b backup status`; deleting a point never touches backup data).
- `--no-env` flag on `l8b deploy`/`l8b ship` — exclude build-time env files entirely (skips `.env*` auto-discovery).

### Changed
- **Raw host ports: explicit `HOST:CONTAINER` only + conflict pre-flight** — container-only `ports:` entries (`"3000"`) are never published on the host and no longer require the raw-ports capability (services reach each other over the managed network; expose externally with a route). Only explicit `HOST:CONTAINER` mappings publish, pinning the host port you chose; pinned ports are checked against running containers before create, failing with `host port N is already in use on this node` instead of a Docker 500 mid-start.
- **Minimal compose compatibility output** — ship/deploy print only the public-service route, capability requests (+ grant prompt), and unsupported-field errors; the full findings dump (Supported / Adapted / Overridden boilerplate) is gone. The dashboard deploy form still shows the full report.
- **Build-time env never touches your `.env` files** — the CLI no longer merges/renames/rewrites any `.env*` file during builds. Dockerfile builds include the selected files in the context via the generated `<Dockerfile>.dockerignore` (marker-headed, removed after; a user-authored one is left alone). Railpack builds parse the files and pass them as native Railpack build-time env (BuildKit secret mounts — values never in argv or image layers). Multi-service: Railpack services get root + service dir vars; Dockerfile services get their own dir's files only. `l8b ship` replaces the four-way secrets prompt with one confirm (Use these files / Pick specific / Skip); `l8b deploy` and the MCP deploy tool now auto-include local `.env*` (use `--no-env`/`no_env` to opt out); `--secret` is honored on compose deploys.
- **Settings is a page, not a modal** — `/settings` with General, Access Tokens, and Backup as sub-pages (`/settings/general|tokens|backup`, deep-linkable, admin-gated). The old cramped settings modal is gone.
- `l8b platform domain set/show` — change or show the platform domain from the CLI (admin scope; `--ack-dns` accepts DNS warnings; polls the change job). Without dashboard access: `install.sh set-domain <domain>` changes it on-server (`docker exec litebin-orchestrator /app/litebin-orchestrator set-domain <domain>` + restart) and re-registers agents best-effort.

### Fixed
- **Backup coverage & restore fixes** — `/backup/status` now reads the real Litestream LTX store (file count, size, coverage window from store creation bounded by the 30-day retention) instead of per-"generation" mtimes that made "backup started 4s ago" reset every few seconds; restore passes litestream 0.5's required positional DB path (previously failed with "database path or replica URL required"); restore quick picks (10m/1h/6h/12h/24h) are gated to actual coverage with a custom date-time picker; timestamps display in local time with clean second-precision UTC on the wire.
- **`l8b ship`/`l8b deploy` could delete the project's `.env`** — the build context guard removed `.env` unconditionally on cleanup; when no secrets were selected there was no backup, so the user's real file was deleted. The guard no longer manipulates `.env` files at all. `l8b cleanup` now only sweeps generated ignore files (marked `# generated by l8b`; leftovers from interrupted builds are also self-healed on the next build).
- Cloudflare record deletion is scoped to a new `dns_records` ledger of records LiteBin created — domain changes, syncs, and "Remove Cloudflare" no longer delete user-created records under the platform domain (e.g. `mail.{domain}` at a zone apex); existing records backfill into the ledger on first sync.

## [0.4.4] - 2026-10-06

### Added
- **MCP-first setup — the `setup` tool** — registering the LiteBin MCP via `npx -y l8bin-mcp` is now the whole install; the new `setup` MCP tool configures the rest in-session: it reports a state (`unconfigured | needs_binding | ambiguous | misconfigured | pairing_pending | configured`) with the exact next call, starts device pairing (returns the `approval_url` to relay to the user), completes it (storing the credential and writing `server` into the workspace `l8b.toml`), or binds an existing login. Unauthenticated tool failures under the MCP hint the `setup` call instead of `l8b login`. `l8b init` now prompts for the server (pick from stored logins or pair a new one) instead of silently omitting it when several logins exist. The npx shim serves the new tool from this release onward.
- **`l8b init --agents`** — merges a managed `## Deploying (LiteBin)` section into `AGENTS.md` so later sessions (and non-MCP agents) know the workflow: created when the file is absent, appended to user content, refreshed in place on re-run, user content never removed.

### Fixed
- **`l8b doctor` shows the server version and fails on a missing `l8b.toml`** — the server check read `version` from `/health`, which never carried one ("version unknown"); it now fetches it from the read-scoped `/meta` with the authed client. A missing `l8b.toml` is a failed check (✗, exit 1) instead of an informational pass — a workspace without it isn't bound to a server or project.

## [0.4.3] - 2026-10-05

### Added
- The installer offers to install Docker itself (official get.docker.com script) when missing, and points to a VPS bootstrap gist (ssh keys, firewall, fail2ban, unattended-upgrades + Docker) if you'd rather set the box up first.

### Changed
- **The orchestrator is the sole router for the dashboard host** — Caddy now sends it all dashboard-host traffic; the orchestrator serves API routes and streams the rest to the dashboard SPA. This deletes the hand-maintained API path list (which had already drifted); adding an endpoint is now just an axum route. The dashboard needs the orchestrator up.

### Fixed
- Malformed Caddyfile from the installers crash-looped `litebin-caddy` (0.4.2 `/whoami` regression); the bootstrap Caddyfile is now a single orchestrator proxy.

## [0.4.2] - 2026-10-04

### Added
- **Multi-server credentials with enforced targeting** — logins are stored per server and coexist (`l8b logout --server <url>` removes one). Commands resolve their target from `--server` > `l8b.toml` `server` > the single stored login, and refuse with the choices listed when it's ambiguous — no more silent deploys to the wrong instance. `l8b.toml` gains a `server` key; the MCP deploy/status/logs/env tools accept an optional `server` argument.
- **`GET /whoami`** — identifies the credential making the request: token name, scope, and project binding, or the session user. Bare `l8b status` and `l8b doctor` surface it (`Auth: token 'landing-deploy-cli' (scope deploy, project 'landing')`), so agents can ask which access token they are holding. Project-bound tokens can call it.

## [0.4.1] - 2026-10-04

### Added
- **`l8b deploy` records the project in `l8b.toml`** — after a successful deploy the directory remembers its project (and node), so later sessions deploy, check status, and read logs with no arguments. The file holds non-secret facts only (`project`, `node`); commit it.

### Changed
- **`l8b.toml` essentials only** — `port` and `env_file` are gone from the file, and `l8b init` no longer asks for or writes them. The port is set on the first deploy (default 3000 for new web projects) and sticky server-side: redeploys omit it and keep the existing one, `--port` is the only override. `deploy --env-file` still works as an explicit push-time flag.
- **Redeploys may omit `port` in the deploy API** — the server keeps the project's existing one; an explicit port overrides.

### Fixed
- **Token deploys now see the existing project** — the deploy flow looked it up with a session-cookie call, so node pinning, workload type, and port reuse silently didn't apply when authenticating with a token.

## [0.4.0] - 2026-10-04

### Added
- **Deploy token scopes — cumulative `read < deploy < manage < admin`** — API route groups now accept scoped Bearer tokens: read (projects, stats, logs, deploy-logs, nodes, `/meta`), manage (+ stop/start/recreate, service ops, project/service settings, routes, capabilities), admin (+ project delete, volumes, node lifecycle, token CRUD, global settings). Existing tokens migrate to `deploy`, which now also grants read — a deploy token can finally verify its own deploy (token-based deploys previously couldn't poll status/logs, silently degrading CI). Project-scoped tokens are confined to their project's paths; `POST /deploy-tokens` accepts `scope` (default `deploy`); admin tokens remain mintable from a session only. Read-only tokens cannot deploy.
- **`GET /meta`** — non-sensitive platform metadata (domain, subdomains, routing mode, version) so CLI/agents can compute project URLs without the Cloudflare secrets that `GET /settings` returns. Added to the caddy proxy whitelist (runtime route sync, `Caddyfile`, `install.sh`, `install-windows.ps1`).
- **Runtime env API with write-only values** — `GET /projects/{id}/env` returns keys with masked previews only (never plaintext); `PUT /projects/{id}/env` (manage scope) merges or replaces, validates keys/values, and applies on the next container start via the existing recreate path. Storage stays the node-local `projects/<id>/.env` (local filesystem or the node's agent over mTLS). Responses include a `pending_apply` flag (env differs from what the container was last started with). Audit logs record who set which keys — values are never logged.
- **`l8b env list/push`** — push runtime secrets from a file or stdin only (`--file`, `--stdin`, `--replace`, `--apply` to recreate and wait for running). Suggested agent workflow: `sops -d env.prod | l8b env push myapp --stdin --apply`. Works with deploy tokens (new bearer-capable API helpers; `fetch_platform_domain` now prefers `GET /meta`).
- **Agent env endpoints** — `GET/POST /internal/env` (mTLS) read/write the node's project `.env`, typed via the shared `agent_api` contract.
- **Dashboard: pairing approval page (`/connect`)** — enter the code, review the client name and requested scope, approve/deny with a scope selector and optional project binding, with "only approve codes you initiated" warnings. Completes the device-pairing flow end to end.
- **Dashboard: environment modal** — masked key list, `pending_apply` banner, and a write-only editor with Save / Save-and-apply; unconfigured projects get Save-and-start, replacing the old "resume from the CLI" dead end. Entry point: card ⋯ menu → Environment.
- **`l8b login` offers both auth methods** — interactive choice between dashboard-approval pairing (recommended) and username/password session login; `--pair` / `--password` skip the menu for scripts. Pairing prints a short-lived code and the `/connect` URL, waits for approval from an authenticated browser session, and stores the issued scoped token — no passwords in terminals, and `--scope` sets the requested level (default manage; the approver decides). CI/JSON mode without a method fails with a hint.
- **Open-in-browser added for easy access to connect** — the pairing URL now embeds the code (`/connect?code=…`, the page pre-fills it), and `l8b login` offers to open it in the default browser when run in a terminal.
- **`l8b deploy --env-file <path>`** — one-command deploys: build → deploy → push runtime env → recreate to apply (applies on next start when the deploy hasn't reached running).
- **`l8b ship` runtime-env step** — the "Awaiting runtime configuration" pause now offers pushing a local `.env` file (picked from the directory or entered manually) instead of telling you to edit the file on the node.
- **`l8b init` + `l8b.toml`** — per-repo project defaults (project, port, node, env_file) consumed by `deploy`, `env`, `status`, `logs`, lifecycle verbs, and `domain`; any agent opening the repo discovers the project without being told. `--mcp` also writes the workspace `.mcp.json` for the upcoming MCP server.
- **`l8b doctor`** — server/auth/docker/config sanity checks with recovery hints (`--json` supported); non-zero exit when unhealthy.
- **`l8b setup --server <url>`** — first-run bootstrap: creates the admin account on a fresh server (when none exists), then pairs via the dashboard.
- **`l8b domain set/remove`** — custom domain management from the CLI.
- **Auth-endpoint rate limiting** — per-IP fixed windows on `/auth/login` (10/min), `/auth/device/start` (5/min, plus a 100-pending-code cap), and `/auth/device/token` (30/min), keyed by the proxy-appended client IP (spoofing the first XFF entry doesn't help; direct/unproxied access is exempt).
- **`npm l8bin-mcp` shim** — a zero-dependency npm package that runs the MCP server via `npx -y l8bin-mcp`, using an existing `l8b` on PATH or downloading the latest release binary on first use (cached under `~/.l8b/shim/`; `L8B_BIN` overrides). Enables registry listings and one-liner installs without pre-installing the CLI. Publishing is automated: a workflow publishes the package with provenance on every GitHub release, syncing its version to the release tag (needs an `NPM_TOKEN` secret). `smithery.yaml` at the repo root plus a per-registry submission kit (docs/mcp-registries.md) cover Smithery, Glama, PulseMCP and mcp.so.
- **`l8b mcp` — stdio MCP server** — every core command as a tool (deploy, status with wait/healthy, list, logs, env list/push, stop/start/restart, url, domain set/remove, confirm-gated delete, doctor). Tools run `l8b <cmd> --json` as subprocesses, so output is protocol-clean, auth comes from the CLI's stored credentials, and l8b.toml defaults apply. `l8b init --mcp` writes the workspace `.mcp.json`; `docs/agents.md` provides an AGENTS.md template.
- **Non-interactive installer** — `install.sh` prompts honor `L8B_INPUT_<VAR>=value` and `L8B_YES=1`, so an agent can drive an install the user opts into.
- **`l8b ship` works with tokens** — the flow no longer requires a session cookie: token-capable calls throughout, and with token auth the new-project path lets the deploy stage the project itself (project creation and CI-token minting remain session-only by design; ship points token users to Settings → Access Tokens instead).
- **Dashboard: access tokens with levels** — "Deploy Tokens" renamed to "Access Tokens"; each token shows a colored scope badge (read/deploy/manage/admin), and creation picks the level via a four-button selector with per-level hints.
- **Dashboard: deploy-time env** — optional KEY=VALUE textarea in the deploy dialog; applied immediately after deploy.
- **Device pairing (`l8b login` backend)** — `POST /auth/device/start` issues a short-lived code (safe to print in chat); the user approves from their authenticated dashboard session (`GET /auth/device` lookup + `POST /auth/device/approve` with scope and optional project binding); the client claims a scoped token via `POST /auth/device/token` (single-claim, 10-minute TTL, deny supported). The `device_code` UUID is the claim secret; the human-typed `L8B-XXXXXX` code only identifies the request.
- **CLI project verbs** — `l8b list` (running-first with URLs), `l8b logs <project>` (`--tail`, `--service`, `--deploy`), `l8b url` (answers "no managed URL" for background projects), `l8b stop/start/restart` (restart recreates and applies pending `.env` changes; stop is idempotent), and `l8b delete` (`--yes` required in CI/JSON mode; admin scope). All support `--json` with exit codes reflecting the resulting state.
- **`--json` machine output for the CLI** — global flag (or `L8B_JSON=1`) prints a single JSON object on stdout and suppresses progress output. Success: `{"ok":true, ...}`; failure: `{"ok":false,"error":{"message","hint"}}` with exit 1 — the hint names the recovery command. Applied to `status`, `deploy`, and `env list/push`.
- **`status --wait/--timeout/--healthy`** — the definitive "is it up?" answer: `--wait` polls to a terminal state and exits 0 only when running; `--healthy` (implies `--wait`) additionally probes the project URL for a 2xx and reports `http_status`/`latency_ms` (skipped for background projects; accepts self-signed certs as a reachability check). Deploy payloads include `duration_secs`; a deploy still `deploying` at poll timeout is reported as such with exit 0 — agents read the field.

### Changed
- **Dedicated "For Agents" page at `/agents`** — rotating ask/answer hero, three-step setup timeline (server install → "set up litebin mcp" → wire the repo), a Claude Code-style session demo, and toolbox/scope strips; landing nav and docs sidebar link to it. Pairing guidance now points agents at the headless `l8b login --server <url> --pair` (AGENTS.md template, llms.txt, CLI hints).
- **Env and pairing UI polish** — constant value masking, per-key env editing with a dedicated bulk-paste view, six-cell pairing code entry, neutral selector colors.
- **Unauthenticated calls on the scoped route groups now return `401` JSON instead of a 307 redirect** — matches what the dashboard and API clients already expect.
- **Docs synced with the scoped-token model** — `api-reference.md` documents the scope ladder and per-endpoint auth (fixing wrong "Public" claims on `GET /projects`), `llms.txt` instructions are task-oriented for agents ("is it up?", write-only env, `/meta`), `env-secrets.md`/`faq.md` lead with `l8b env push` instead of SSH, and `cli-reference.md`, `openapi.json`, and `llms-full.txt` are regenerated from source.

### Fixed
- **Every env looked perpetually "pending"** — the `.env` vs `.env.l8bin` snapshot comparison hashed raw bytes on one side and line-joined content on the other, so any `.env` ending with a newline always reported as changed (visible as a permanently stale "env changed" indicator). Both hashes are now line-normalized (orchestrator + agent), with regression tests.

## [0.3.26] - 2026-10-03

### Fixed
- **502s for running projects after a stack update** — recreating the caddy container drops its per-project network memberships, so every route 502'd until each project was redeployed (first triggered by 0.3.24's compose log-rotation changes recreating caddy). Master caddy and agent-caddy now reconnect to project networks at startup.

## [0.3.25] - 2026-10-03

### Fixed
- **Card "x d ago" stale for auto-stop-off projects** — the activity tracker now updates `last_active_at` for all running web projects, not just auto-stop ones. Background projects show no clock (no routed traffic).
- **Staged single-container deploys stuck at "deploying"** — staging never created the `project_services` row, so the container ran but the project status never reached Running. Staging now seeds the row like compose does; the start path self-heals projects staged before the fix.
- **Redeploys reset stored sleep settings to defaults** — the CLI always sent `auto_stop_enabled: true`, wiping the saved auto-stop/auto-start flags and timeout on every `l8b ship`/`l8b deploy`. Sleep fields are now sent only when explicitly chosen (`l8b deploy --no-auto-stop`); first deploys get platform defaults, redeploys keep stored values, and the orchestrator resolves each field independently (explicit values win).

### Added
- **Update prompts now show compose changes as a unified diff** (`+ added, - removed`) instead of raw `5a6,10` notation.

## [0.3.24] - 2026-10-02

### Fixed
- **A failed update reported success** — compose and build output was piped through `grep` without checking its exit code, so a failed build (e.g. from a full disk) was invisible, and the "is running" check passed because the *old* container was still up. The installer now dies loudly on failure and verifies the orchestrator was actually recreated before claiming the new version is running.
- **`.version` was written before the restart** — a failed or skipped restart left the file claiming the new version while the old one still ran. It is now recorded only after the new version is confirmed running; a declined restart records it as staged, and the next update run detects a staged-but-unapplied update (installed binary newer than the running container) and offers to apply it — no matter how the restart eventually happens.

### Added
- **Built-in container log rotation** — the generated compose (orchestrator 10m×3, dashboard 5m×2, caddy 25m×3) and the `docker run` agent containers (agent 10m×3, agent-caddy 25m×3) now cap json-file logs, so an active Caddy can no longer fill the host disk (a 659MB access log was observed on a 9GB VPS).
- **Caddy gets a soft Go heap cap on small servers** — when the host has under 2GB RAM, the generated compose sets `GOMEMLIMIT=35MiB` to keep the proxy's heap bounded where memory is scarce; boxes with 2GB+ run Go defaults with no extra GC cost.

## [0.3.23] - 2026-10-02

### Fixed
- **Orchestrator memory grew ~400 bytes per proxied request** — the activity tracker's Caddy log tailer parsed every access line into a full `serde_json::Value` DOM plus per-line `String` copies just to read `request.host`; it now borrows a two-field struct and processes lines in place, so steady-state allocation per request is zero.
- **Heartbeat rebuilt all sysinfo tables (processes, disks, networks) every tick** — now refreshes memory only.

### Changed
- **Orchestrator and agent use jemalloc as the global allocator on non-MSVC targets** — freed memory returns to the OS, so container memory tracks live usage instead of the historical peak.

## [0.3.22] - 2026-09-13

### Changed
- **docker-observe proxy now pools its backend socket connections** — the managed HAProxy config sets `http-reuse always` with `pool-max-conn 16`, so observer clients that open a fresh connection per Docker API request no longer cause a new daemon socket connection per call. Existing proxies are recreated with the new config on their project's next start/wake/redeploy.
- **Setup scripts no longer assume build artifacts are in `<project>/target`** — `setup/build.sh` and `setup/prepare-local-release.sh` now resolve the target directory via `cargo metadata`, so they work on machines that use a shared target dir (`CARGO_TARGET_DIR` or `build.target-dir` in `.cargo/config.toml`). Default per-project `target/` is unchanged.
- **Refactor (phase 1): split `litebin-common`'s docker container module and `compose-bollard`'s compat module into smaller files** — no behavior change; public paths unchanged via re-exports.
- **Refactor (phase 2): split the orchestrator's oversized route/status/routing files into smaller modules** — also extracted the route-registration block out of `main.rs` and relocated the routing-provider factory. No behavior change; handler/type paths unchanged via re-exports.
- **Refactor (phase 3): split the CLI's `ship` and `build` modules and moved the deploy/status command handlers out of `main.rs`** — no behavior change; `ship::`/`build::` paths unchanged via re-exports.
- **Refactor (phase 4): deduplicated cross-crate code into shared modules** — shared HMAC agent request signing/verification, container/network naming and Docker-socket path helpers (the documented mirror copies are gone), service-stats wire types moved to litebin-common (the CLI now uses the real type instead of a local mirror), and shared internal-path/compose-file/caddy-name helpers replacing copy-pasted literals.
- **Refactor (phase 5): split the remaining oversized orchestrator and agent route files into smaller modules** — the largest handlers' inline phase-blocks (validate, persist, stage, remote/local deploy, plan mutation, execution) were extracted into named functions with the same statements in the same order. No behavior change; public handler/type paths unchanged via re-exports.

### Added
- **CI quality gate** — new pull-request/push workflow running `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, and `cargo test --workspace`, with the Rust toolchain pinned via `rust-toolchain.toml`. The workspace is now clippy-clean; live Docker tests remain `#[ignore]`d and local-only (documented in `docs/development.md`).
- **Release gate** — the release workflow now runs the same fmt/clippy/test checks on the tagged commit before any build, gates all build jobs on them, and builds with `--locked` from the committed lockfile.

### Fixed
- **Agent re-registration after reconnect failed with 422** — register body was missing `heartbeat_url`; now sent.
- **Deploy token creation returned `201` with an unpersisted token when the DB insert failed** — insert and project-lookup failures now return `500`; deploy-token endpoints are now tested.
- **`l8b deploy --compose` panicked when no compose file was present** — now prints the intended error message.
- **`l8b ship` asked "Direct to agent or relay via master?" when deploying to the local node** — both are the same there; the prompt is now skipped for the local node only.

### Changed
- **Typed orchestrator ↔ agent wire contract** — internal agent endpoints now share request/response structs used by both sides; no wire-format change. See [docs/agent-api.md](docs/dev/development.md).

## [0.3.21] - 2026-08-08

### Fixed
- **Agent Caddy never joined project networks (`project not found`)** — the agent connected `litebin-caddy` (the master's Caddy) to project networks instead of `litebin-agent-caddy` (its own), so it couldn't resolve project containers. Now uses the correct container name.
- **Duplicate DNS records for custom alias routes** — alias routes created both `{alias}.{domain}` and `{alias}.{project}.{domain}` Cloudflare entries. Now each route type gets one: `alias` → `{alias}.{domain}` (short), `subdomain` → `{alias}.{project}.{domain}` (namespaced).

## [0.3.20] - 2026-08-07

### Fixed
- **Remote-agent project routes looped back to the agent's own `:443` (400/connection reset)** — `container_upstream` was only set for local projects, so the agent's Caddy fell back to `upstream` (the node's public IP) and proxied the request to itself. Now set for all projects; the agent dials the container directly over the Docker network.
- **Custom alias/subdomain routes not synced to Cloudflare** — `project_routes` alias entries (`{alias}.{domain}`) got a Caddy route but no Cloudflare DNS record, so they never resolved. DNS sync now creates A records for these hostnames (pointing to the project node's IP), matching the Caddy config.

### Changed
- **Interactive compose deploys now stage through the env checkpoint on every deploy** — first deploy and redeploy both stage (lenient) → show the node `.env` path → Start, so runtime env can be updated in the same flow. CI (`l8b deploy`) is unchanged (deploys directly).

## [0.3.19] - 2026-08-07

### Fixed
- **Compose `${VAR:?}` is no longer enforced at staging** — required variables are checked at container start (when the node `.env` is complete), not during staging.

## [0.3.18] - 2026-08-07

### Fixed
- **Direct upload 502 (Caddy couldn't reach the upload server)** — the `/__l8b_upload` route and the on-demand `ask` endpoint used `host.docker.internal`, which doesn't resolve in the agent Caddy container. Both now use the container DNS name `litebin-agent` (matching how the orchestrator already addresses the agent over the shared Docker network).

## [0.3.17] - 2026-08-07

### Fixed
- **Direct upload killed agent `:443`** — the `/__l8b_upload` route had an invalid `"name"` field, so Caddy rejected the whole config and fell back to its `:80`-only Caddyfile (`connection refused`). Removed the field.

## [0.3.16] - 2026-08-07

### Fixed
- **Agent Caddy config clobbered on every orchestrator sync** — `/caddy/sync` pushed the orchestrator's config raw, wiping the `/__l8b_upload` route, the SNI=`agent` cert, and the agent-local `ask` endpoint every few minutes (so direct uploads and autonomous TLS issuance broke until the next local rebuild). All agent-local enrichments are now applied in one place on every config push (startup, local rebuild, and `/caddy/sync`), so the orchestrator can no longer clobber them.
- **Direct-upload commit error now self-describing** — `missing image_id in commit response` includes the actual HTTP status and body, so a truncated/empty response (e.g. a connection dropped during a long `docker load`) is distinguishable from a genuine server error.

## [0.3.15] - 2026-08-07

### Fixed
- **On-demand TLS issuance broken (agent sites)** — the agent Caddy's permission check pointed at the master's public HTTP `/caddy/ask`, which redirects http→https; Caddy's ask client refuses redirects, so new/renewing site certs failed to issue. Agents now use their own `/internal/caddy-ask` over the loopback/Docker network (permission + ACME happen entirely on-agent, no master contact — restoring Mode B autonomy for TLS).
- **Direct-to-agent upload TLS handshake** — connecting to the agent by raw IP sent no SNI, and the agent Caddy had no cert to match (on-demand only), aborting the handshake. The agent now always loads its own cert (SAN=`agent`) for SNI=`agent`, and the client connects via hostname `agent` (pinned to the node's IP) so SNI=`agent` is sent. No new certs/DNS/port.

## [0.3.14] - 2026-08-07

### Added
- **Resumable chunked image upload** — Image tars are now uploaded in 32 MiB chunks with per-chunk auto-retry; a dropped chunk is resent instead of restarting the whole image. Uploads resume from the chunks the server has already confirmed (across attempts, re-mints, and client restarts), and the progress bar reflects server-confirmed bytes rather than rewinding to 0. Applies to all destinations — local node, relay via master, and direct to agent.
- **Direct-to-agent upload** — Remote-agent images can be pushed straight from the client to the agent over `:443`, skipping the master relay entirely. The CLI prompts for "Direct to agent (recommended) / Relay via master" when the node has a public IP; nodes without one fall back to relay automatically. Uses the agent's existing CA-signed cert with hostname verification skipped (same posture as master↔agent), so no new certs, DNS, or install step.
- **`--upload` flag for `l8b deploy`** — Force the upload path in CI/scripts: `--upload direct` (client → agent), `--upload relay` (client → master → agent), or `--upload auto` (default; direct when the node supports it, else relay). Applies to both single-image and compose deploys.
- **Prompt to retry image upload** — Alongside existing 3 auto retry, after that fails prompt user to retry or not.

## [0.3.13] - 2026-08-06

### Fixed
- **Project delete failed when its node was offline/destroyed** — remote container cleanup is now best-effort: an unavailable node is skipped and the project record is still deleted, instead of blocking on the agent.
- **Offline-node projects freeze in the dashboard** — a remote project whose node is offline now shows an overlay with only Details (read-only DB view) and Delete; all other actions are blocked. Mutating API calls (start/stop/recreate/restart-service) return a clear `503 node is offline` instead of hanging or emitting an internal "node client unavailable" error.

## [0.3.12] - 2026-08-06

### Fixed
- **`/nodes/image-stats` hung ~30s with an offline node** — now queries online nodes only (skips re-probing offline ones each call) with a 5s per-node timeout, fetched concurrently.
- **Delete node failed with FK error 787** — returns a clear `409` listing the projects that must be deleted first, instead of the raw foreign-key failure.

## [0.3.11] - 2026-08-05

### Added
- **Repo-relative bind-mount warning** — compat report notes that `./…` sources are remapped but their contents aren't shipped to the node; use `build:` to bake them in.
- **Shared build dedup** — services with an identical `(context, dockerfile)` are built and uploaded once, then share the image ID.
- **`litebin.oneshot` label** — marks a fire-and-forget init task as one-shot (completed, not stopped) when no other service depends on it via `service_completed_successfully`.

### Fixed
- **Compose raw-ports ignored host-port remaps** — `HOST:CONTAINER` mappings now bind the host port instead of forcing host = container port.
- **Capability-grant prompt hidden behind spinner** — spinner is suspended during the interactive confirm.
- **Compose build failed on Windows** — `\\?\` verbatim prefix from `canonicalize()` is now stripped via `dunce`.

## [0.3.10] - 2026-08-04

### Fixed
- **Installer update as non-root on root-owned install** — `update`/`certs` now detect `/opt/litebin` regardless of invoking user (matched what the menu reported); when the dir isn't writable, it fails with a clear message and the exact `sudo bash -s …` command instead of a misleading "not found".
- **`${VAR:?msg}` tripped at deploy time** — Required-var check is now enforced only at container start (on the node, with its `.env` loaded); central validation is lenient since it has no access to runtime secrets.

## [0.3.9] - 2026-08-04

### Added
- **Live platform domain Settings** — Domain and dashboard subdomain are DB-backed after install; changing domain runs a confirmed preflight + progress job (routes, agents, Cloudflare cleanup/sync). Dashboard subdomain save syncs routes and re-registers agents.
- **Tryout install** — Installer asks if a domain is ready; if not, sets `DOMAIN={public_ip}.sslip.io` with `master_proxy` (full features; LE may fail). Upgrade later via Settings.

### Fixed
- **Remote project status flipped to stopped** — Periodic Docker sync only reconciles local-node projects; remote container IDs were checked on the master and wrongly marked stopped.
- **Compose env interpolation** — Self-referential vars (e.g. `PUBLIC_URL: ${PUBLIC_URL:-default}`) resolved to their own literal instead of the default; added the `${VAR:?msg}` operator (now errors instead of silently emptying).

## [0.3.8] - 2026-07-21

### Fixed
- **Project delete on agents** — Disconnect remaining endpoints (agent/caddy) before removing project networks; stop joining `*-docker-observe` networks on agent/orchestrator startup.
- **Remote compose delete leaves files** — Pass `project_volumes` to the agent on delete (was always empty for Compose); remove relative binds under `/app/projects` on agents.

## [0.3.7] - 2026-07-20

### Fixed
- **Agent docker-observe on remote nodes** — Write project files under `/app/projects` when mounted (agent `WORKDIR` is `/etc/litebin`), so HAProxy config reaches the host bind path instead of leaving an empty `haproxy.cfg` directory.

## [0.3.6] - 2026-07-20

### Changed
- **Installer firewall hints** — Master vs agent ports; ask agent API port before opening/warning.
- **Installer menu** — Shows master/agent installed status and version.
- **Cert messaging** — Clearer generate/regenerate/show-bundle and agent paste hints (`bash -s certs`).
- **Certs on agents** — Cert management refused on agent-only hosts.
- **mTLS docs** — Shared agent identity + per-node `agent_secret` (not unique per-agent certs).

### Fixed
- **Certs volume mount** — Compose `/certs` mount added correctly; orchestrator force-recreated when new.
- **Installer path under sudo** — Finds `/opt`, `$HOME`, or `SUDO_USER` install; clearer same-user error.
- **Dashboard deep-link reload 404** — Release packages `nginx.conf` + runtime Dockerfile with the dashboard; install unpacks them (SPA `try_files` → `index.html`).

## [0.3.5] - 2026-07-19

### Added
- **Compose compatibility report** — Deploy validates Compose files and reports supported, translated, overridden, permission-required, and unsupported fields instead of silently ignoring them.
- **Project capabilities** — Explicit grants (`docker-access`, `raw-ports`) replace ad-hoc permission toggles. Compose deploy can request them; users approve in CLI/`l8b deploy --grant-capability` or the dashboard validation step. Existing Compose projects manage grants under Settings → Capabilities.
- **Background project runtime** — Image and Compose projects can run without managed HTTP ingress or request-driven sleep/wake behavior; their reserved hostname serves LiteBin's generic not-found page.
- **Background project deploy UX** — CLI and dashboard deploy flows explicitly select Web or Background projects, skip public service and port controls when appropriate, report “No managed URL,” and hide incompatible URL, domain, and route actions.
- **Safe Docker observation** — Added explicit `docker-observe` grants. LiteBin always removes workload socket mounts, injects `DOCKER_HOST` only for requesting services, and uses a fail-closed proxy restricted to read-only observation endpoints; legacy mutating `docker-access` is unavailable.
- **Docker observation across workload types** — Extended the managed HAProxy observation sidecar to image and Compose projects, isolated it to approved requesters, and added a live Docker policy test for allowed reads and denied mutations.
- **Permission-gated host agents** — Added `host-network` for background Compose services on Linux rootful Docker nodes, including loopback-only Docker observation and compatibility validation for host-network workloads.

### Changed
- **Workspace Rust formatting** — Added a shared 120-column rustfmt configuration and formatted every Rust crate consistently.
- **Host-network platform handling** — Relies on Docker to reject unsupported host-network platforms while retaining rootful Docker and agent protocol checks;

### Fixed
- **Dashboard log viewer strips ANSI** — Container logs with terminal color codes render as plain text instead of raw escape sequences like `\u001b[95m`.
- **`/compose/validate` proxied to orchestrator** — Added `/compose/*` to Caddy API path matchers so validation requests no longer hit the dashboard (405).
- **Completed service status display** — One-shot jobs are excluded from running/degraded counts and use a distinct completed indicator in service views.
- **Docker observation lifecycle safety** — Reuses healthy observation proxies during partial operations, recreates dependent host-network observers when an ephemeral endpoint changes, and removes the proxy after the final requester stops.
- **Identity-safe remote stopping** — Full-project and per-service remote stops resolve current containers by deterministic project and service identity, so retries remain correct after replacement responses are lost.
- **Host-network deployment preflight** — Validates the selected node's live host-network eligibility before persisting project state, capability grants, services, volumes, or staged artifacts.
- **Compose project disk usage** — Aggregates root filesystem usage across current Compose service containers, including one-service background projects without a project-level container ID.

## [0.3.4] - 2026-07-17

### Added
- **Gated first deploy for runtime configuration** — Interactive `l8b ship` now stages the first deployment (compose + target-node `.env`) without starting containers, pauses with **Awaiting runtime configuration**, and only starts after confirmation. Redeploys are unchanged. Interrupted first deploys can resume via **Resume deployment**.
- **Explicit first-deploy project states** — New projects start as `pending`, become `unconfigured` after staging (image/compose + runtime `.env`), then move to `deploying` on confirmed start. Dashboard badges distinguish **Pending** vs **Awaiting configuration**.

### Changed
- **CLI `ship` cleanup** — Deduplicated interactive and noninteractive compose deploy paths (shared load/build-summary/prepare helpers), removed unreachable Compose port scanning, and clarified first-deploy pause/resume wording.

### Fixed
- **Waker ignores unconfigured projects** — Opening a staged project's URL no longer auto-starts containers; status stays `unconfigured` until the user confirms start from the CLI.
- **Waker also blocks pending projects** — Opening a `pending` project's URL does not auto-start; the project stays paused until artifacts are staged and start is confirmed.

## [0.3.3] - 2026-07-17

### Fixed
- **Compose one-shot services** — Dependencies with `service_completed_successfully` are tracked as completed (`is_oneshot`), ignored for project health/degraded status, and skipped on partial wake recovery (orchestrator and agent).

## [0.3.2] - 2026-06-25

### Fixed
- **`l8b deploy` auto-redeploys existing projects** — Falls back from `POST /deploy` (create) to `PUT /deploy` (redeploy) on 409 Conflict, so CI re-runs no longer fail when the project already exists.

## [0.3.1] - 2026-06-25

### Fixed
- **Landing docs site** — Sticky sidebar, mobile drawer, hash-routed cross-doc links, and full markdown rendering (tables, CRLF, lists, blockquotes); synced architecture deep-dives into sidebar and deploy workflow.
- **Release docs assets** — Upload `openapi.json`, `cli-reference.md`, and `llms-full.txt` as an artifact so they reach the release job (and add the missing `cli-reference.md` to the release file list).

## [0.3.0] - 2026-06-24

### Added
- **Reserved-port check for `allow_raw_ports`** — LiteBin service ports (80, 443, 2019, 5080, 5083, 8443) are silently skipped instead of crashing on "port already allocated".
- **Port constants in `litebin-common`** — Single source of truth for Caddy (80/443/2019), orchestrator (5080), and agent (8443/5083) ports. Orchestrator and agent config fallbacks now reference these constants instead of inline string literals.
- **Volume permission handling for non-root containers** — Automatically chowns relative bind mount directories before starting a container, based on the image's `USER` directive.
- **OpenAPI spec** — Auto-generated via utoipa, served at `/openapi.json` and `/llms.txt`.
- **Scalar API docs** — Interactive API reference at `/docs` (orchestrator and landing site).
- "Allow raw ports" and "Allow Docker access" toggles to Deploy New App form (compose mode).
- **Biome for linting + formatting** — Replaced ESLint with Biome (Rust-based, 10–25x faster). Single `biome.json` config, pre-commit hook via nano-staged.
- **Agent image inspect endpoint** — `GET /images/inspect` resolves any image reference to its sha256 digest. Used by orchestrator for digest-based cleanup on remote nodes.
- **Admin password reset subcommand** — `litebin-orchestrator reset-password` for recovering from a forgotten admin password (run via `docker exec`); not exposed via HTTP.

### Changed
- **Digest-based image cleanup on redeploy** — Old Docker images are now removed by their sha256 digest after redeploy, including same-tag updates (e.g. `nginx:latest` → `nginx:latest`). Previously, same-tag redeploys left the old version as a dangling image forever.
- **Per-service image cleanup on project deletion** — Deleting a multi-service project now cleans up all service images (not just the public service). Images shared with other projects are skipped automatically.
- Extracted `capture_service_digests()` helper to deduplicate digest capture logic across deploy, compose, and recreate flows.
- **Frontend code cleanup** — Extracted `HomePage` from `App.tsx` into its own component with custom hooks (`useHomeData`, `useSettings`, `useNodes`).
- **Typed status enums** — Replaced bare status strings with enums across backend and frontend.
- **Graceful shutdown** — Orchestrator and agent handle SIGTERM/SIGINT: stop accepting new connections, drain in-flight requests, cancel background tasks (janitor, heartbeat, activity tracker, route sync, periodic sync), close DB pool, and log each step.
- **Startup complete log** — Single clear `"startup complete — accepting connections"` log with addr, domain, and version after all init is done (replaces the ambiguous `"starting server"` message).
- **Typed Docker error classification** — `DockerErrorKind` enum replaces fragile `e.to_string().contains("404")` checks with pattern-matching on bollard error variants.
- **Split `docker.rs` into modules** — `litebin-common/src/docker/` now has `mod.rs` (types + struct), `container.rs` (lifecycle), `image.rs` (images, networking, volumes, stats), `tests.rs`.
- **Typed DB/Cloudflare error matching** — UNIQUE constraint detection uses SQLite error code 2067 instead of string matching. Cloudflare duplicate-record detection uses error code 81057 instead of message string.
- **Module splits** — Split large route files into directory modules: agent `containers.rs`, agent `waker.rs`, orchestrator `waker.rs`. Public APIs unchanged.
- **Shared code** — Extracted proxy utilities (`HOP_BY_HOP`, `is_hop_by_hop`, `wants_json`) to `litebin-common`, deduplicated `COMPOSE_FILE_NAMES` across agent/orchestrator/CLI, extracted `is_windows_drive_path()` helper.

### Fixed
- **All Biome lint errors** — Fixed 47 lint errors (a11y: button types, label associations, SVG titles, keyboard handlers; correctness: exhaustive deps, no-redeclare; suspicious: array index keys).
- **Pre-existing TypeScript errors in `ProjectCard`** — API functions `redeployProject`, `stopProject`, `startProject`, `deleteProject` now return `Promise<string[] | undefined>` to match the `handleAction` signature.
- **Silent failure logging** — DB errors and status transition failures that were silently discarded now produce `tracing::warn`/`error` logs. Existence guards (duplicate checks, TLS validation) return 500 on DB error instead of silently bypassing guards.
- **Delete modal volume classification** — Relative bind mounts (`./data`) were incorrectly shown as "Absolute bind mounts — not removed". Scoped paths now use `projects/{id}/...` instead of container-internal `/app/projects/...`.
- **Silent deserialization** — Volume and metadata JSON serialization failures no longer silently produce empty strings (which destroyed data on disk/DB). Volume deserialization failures now log errors instead of silently dropping volumes. `serialize_volumes()` helper returns `None` on failure.
- **DNS sync safety** — DB failure during DNS sync now aborts instead of proceeding with empty project list (which would delete all DNS records). Master Caddy `/load` failure now returns error instead of silently continuing.
- **Silent agent HTTP call logging** — Container stop/remove/cleanup calls to remote agents now log errors instead of silently discarding them. Waker no longer transitions to "Running" on non-JSON agent response.
- **Missing `docker-compose.yaml` in scan** — Docker scan now checks all compose file name variants.
- **Docker socket handling** — Containers with `/var/run/docker.sock` mounts no longer fail deploy/recreate when "Allow Docker access" is disabled; socket is stripped silently with a warning toast. Proxy sidecar waits for network readiness before dependent services start.
- **Non-fatal port mapping** — `run_service_container` no longer fails when a container exits immediately (e.g. missing docker.sock); returns port=0 and lets status polling resolve it.
- **PHP-style entrypoint init** — Added `FOWNER` + `FSETID` to the capability whitelist. Fixes PHP/Apache images that fail with `chmod: /tmp: Operation not permitted` during init.
- **Compose-only deploys stuck on "starting"** — Route resolver skipped projects with `mapped_port = NULL`, but compose deploys never bind host ports. Changed the guard to check `internal_port` (the in-container listen port), which is what the upstream dial address is actually built from.

## [0.2.17] - 2026-05-08

- **Async deploys with progress** — Deploy endpoints run in background, dashboard shows live progress modal with streaming logs, CLI polls with inline output. `l8b status --project <id>` shows deploy status and logs.
- **Local image check before pull** — Skips Docker Hub pull when image exists locally (deploy, start, recreate, waker). Only Redeploy force-pulls. Reduces rate limit usage.
- **Docker pull progress in deploy logs** — Deploy logs now show Docker's native pull output (layer status, download progress).
- **Docker Hub auth and tag fix** — `LITEBIN_REGISTRY_AUTH` / `LITEBIN_REGISTRY_URL` env vars for registry authentication. Fixed Docker API pulling all tags when no tag specified (now defaults to `:latest`).

## [0.2.16] - 2026-05-06

- Fix redeploy resetting sleep and per-service resource settings — Preserves `auto_stop_enabled`/`auto_start_enabled` on redeploy when not explicitly provided. Preserves dashboard-set memory/CPU overrides on compose redeploy when compose YAML doesn't specify them.
- Fix single-service compose showing "web" as service name — Now queries `project_services` for the real service name.

## [0.2.15] - 2026-05-06

### Added
- **Deploy Docker Compose from dashboard** — "Deploy New App" modal now has a toggle between "Docker Image" and "Docker Compose" modes. Compose mode shows a textarea to paste compose YAML with prebuilt images. Settings (sleep, resources, node picker) are shared across both modes.
- **`deploy_type` column** — Projects now track whether they were deployed as `"image"` or `"compose"`. Used in the dashboard to show compose-specific UI (Docker Compose label with service count, readonly image/port, hidden command override, services badge) for all compose projects including single-service ones.

### Fixed
- Fix HTTP→HTTPS redirect not working — Caddy JSON config with `listen: [":80", ":443"]` on a single server doesn't auto-redirect like the Caddyfile adapter does. Added an explicit 308 redirect route to all client-facing config generators (`sync_routes`, `MasterProxyRouter`, cloudflare master/agent). Skipped for localhost domains.
- Fix compose deploy routing 503 — Caddy was dialing `litebin-{id}:{port}` (hardcoded single-service name) for single-service compose projects, but the actual container is named `litebin-{id}.{service_name}`. Now always queries `project_services` for the real service name, so compose projects route correctly regardless of service count.
- Fix stop button not showing "Stopping" state — Stop button now uses the same `handleAction` pattern as start/redeploy, setting a loading state immediately on click instead of fire-and-forget. Shows spinner while the API responds.

### Changed
- Dashboard cleanups
- **Docker image pull progress logging** — Pull progress (layer, status, download %) now logged at info level instead of debug, making it visible in orchestrator logs without debug mode.

## [0.2.14] - 2026-05-01

### Added
- **`l8b status` command** — Shows CLI version, login state, server version, logged-in user, nodes (one per line with name, status, version, architecture), and total project count. Shows login hints when not authenticated. Powered by a single `GET /status` API call.

### Fixed
- Fix docker-socket-proxy not stopping with the project — all stop paths (manual, janitor, remote) now stop the proxy when `allow_docker_access` is enabled. Added compose labels so Docker Desktop groups it with the project.

## [0.2.13] - 2026-04-30

### Fixed
- Fix bind mount data not appearing on host filesystem — `scope_volume_source` returned a container-internal path (`/app/projects/...`) that Docker resolved on the host where that path doesn't exist. Now the orchestrator/agent auto-detect the host-side path by inspecting their own container mounts via Docker API, and translate bind mount paths before sending them to Docker.
- Fix global default memory/CPU settings not applying to new deploys — `DockerManager` was initialized with hardcoded 256MB/0.5 CPU constants and never read from the settings table. Now reads actual defaults from DB at startup and updates live when settings change (no restart needed).
- Fix CPU % always showing 0% on project cards — Docker stats API with `one_shot: true` returns a single instantaneous snapshot with no previous sample to compute a delta against. Now caches previous CPU samples per container and computes deltas between consecutive readings. First poll returns 0% (expected), subsequent polls show accurate values.
- Fix DNS records removed for stopped projects — DNS sync only kept records for running, degraded, or stopped projects with a custom domain. Stopped projects without a custom domain (e.g. subdomain-only projects) lost their DNS entry, breaking auto-wake. Simplified to a single query over all projects regardless of status — DNS is only removed when a project is deleted, never when stopped.

## [0.2.12] - 2026-04-29

### Fixed
- Fix relative bind mounts (e.g. `./data:/container/path`) in compose failing with "invalid characters for a local volume name". The path was not resolved to an absolute path, so Docker treated it as a named volume.

## [0.2.11] - 2026-04-29

### Added
- **Docker socket proxy** — Per-project "Allow Docker access" toggle injects a `docker-socket-proxy` service into multi-service projects, restricted to only the project's own containers via label filtering. Enables inter-service container management (exec, logs, stats, restart) without exposing the Docker socket. Follows the same pattern as "Allow raw ports" — toggle in dashboard, flag in DB, pushed to agent.
- **Standard Docker Compose labels** — All containers now get `com.docker.compose.service` and `com.docker.compose.project` labels, matching what Docker Compose sets natively. Enables tooling that relies on standard compose labels (e.g., service discovery by label).
- **Raw port support for compose deployments** — Per-project "Allow raw ports" toggle (dashboard → Settings → General) exposes all compose service ports directly on the host (TCP/UDP), bypassing Caddy. Enables game servers (UDP), databases, and voice servers alongside HTTP apps. Off by default — only affects multi-service compose projects and takes effect on restart.
- **compose-bollard: `stdin_open`, `tty`, `restart`** — Compose fields now pass through to Docker container config. Supports interactive shells (e.g. sending commands to Minecraft server) and custom restart policies (`always`, `unless-stopped`). LiteBin's default `restart: no` only applies when compose doesn't specify one.

### Fixed
- Fix raw port binding using ephemeral port (`0`) instead of the compose-declared port. Raw ports now bind to their actual port number (e.g., `19132/udp` binds host port 19132, not a random one).
- Fix www→bare domain redirect producing a trailing `}` in the URL. The Caddy placeholder `{uri}` was double-escaped in the Rust format string.

### Changed
- **Multi-service routing now goes directly to containers** — All running projects (single and multi-service) get direct Caddy→container routes. Previously, multi-service projects always proxied through the orchestrator, which broke WebSocket, gRPC, SSE, and other non-HTTP protocols. Caddy's 502/503/504 fallback to the orchestrator handles auto-wake when containers are down. Service health is now handled by Docker's `restart: unless-stopped` policy (recommended in compose files) instead of per-request orchestrator health checks.

## [0.2.10] - 2026-04-27

### Added
- **Cross-platform builds** — `l8b ship` and `l8b deploy` now automatically detect the target server's architecture and build Docker images for the correct platform (`linux/arm64`, `linux/amd64`, etc.). Fixes `exec format error` when deploying from an x86_64 machine to an ARM VPS (or vice versa). Works for Dockerfile, Railpack, and compose builds.
- **Node architecture and recommendation** — `/nodes` API now returns each node's `architecture` and a `recommended` flag (least-loaded online node). CLI node picker shows architecture and pre-selects the recommended node. "Auto" option removed — nodes are always explicitly selected.

### Fixed
- Fix per-service settings (memory/CPU) failing with "service not found" for multi-service projects — the handler queried a non-existent `id` column on `project_services`.

### Changed
- Node picker in `l8b ship` now shows architecture (e.g. `arm64`) and marks the recommended node instead of offering an "Auto (least loaded)" option.

## [0.2.9] - 2026-04-26

### Changed
- Unified single-service and multi-service code paths — `start_services()` / `stop_services()` now handle both, eliminating ~500 lines of duplicated branching. Waker uses one running path for all local projects.
- Stats endpoint performance — removed per-poll Docker sync (relies on 60s periodic sync), parallelized container stats queries, added disk cache for stopped containers.
- Custom routes auto-wake — added `handle_response` to catch 502/503/504 on custom path/subdomain routes and proxy to orchestrator for wake.

### Fixed
- Fix partial service start setting project to "running" when other services are still stopped — now correctly derives status from aggregate service states.
- Fix remote multi-service stop/start only operating on one container — now stops all service containers and uses batch-run for start.
- Fix waker marking all services "running" on agent wake report — now updates only the specific service and derives project status.
- Fix janitor failing to stop containers — pre-loads container IDs before status transition (which was clearing them).

## [0.2.8] - 2026-04-26

### Fixed
- Fix on-demand TLS certificate issuance failing — `waker_intercept` middleware was intercepting Caddy's internal permission check (`/caddy/ask`) because the request came from the orchestrator's Docker hostname, which wasn't in the middleware's allowlist. Internal container requests now pass through to route handlers.

### Changed
- Centralize project status management — replace 67+ raw SQL writes with a single `status` module for atomic cross-table updates, add a SQLite trigger safety net and 60s periodic Docker reconciliation.
- Align agent update flow with master — agent update now shows changelog link, version selection (latest or specific), restart confirmation prompt, and post-restart container health verification.
- Installing agent when agent is already running now redirects to the update flow (same as master already did).
- `install.sh` warns when installing agent on a server that already has master installed (or vice versa), since they typically run on separate servers.
- Filter `docker compose` output during master start/restart to show only container lifecycle events, hiding verbose build steps.

## [0.2.7] - 2026-04-26

### Fixed
- Fix image upload failing with "No such image" — `docker save` produces OCI format tars where the config digest (`docker inspect {{.Id}}`) differs from the manifest digest (assigned by `docker load`). CLI now sends the image tag instead of the config digest. The upload endpoint (orchestrator and agent) resolves the tag to the actual Docker-assigned image ID after loading and returns it, so the deploy step uses the correct reference.
- Fix `--node` flag overriding project's sticky node on redeploy — `deploy` command now checks if the project already has a `node_id` and ignores `--node` if they differ, keeping projects on their original node.

### Changed
- Node selection prompt no longer shows on redeploy when project has a `node_id` set — `ship` reuses the existing node automatically, only prompting for new projects or projects without a pinned node.

## [0.2.6] - 2026-04-26

### Fixed
- Fix image upload falsely failing — `docker save` produces OCI format tars where the image config digest differs from the manifest digest. The upload verification was inspecting by config digest (from `docker inspect {{.Id}}`) but Docker loads OCI images using the manifest digest. Removed the faulty verification since `import_image_stream` already reports errors on actual load failures.
- Fix single-service status sync — stop/start endpoints now update `project_services.status` in addition to `projects.status`, preventing stale "running" entries after stop and dashboard showing "degraded" incorrectly.

## [0.2.5] - 2026-04-26

### Fixed
- Fix image load silently failing on server — switched from `import_image_stream` (sends wrong `Content-Type: application/json`) to `import_image` (correct `Content-Type: application/x-tar`). Docker on some versions rejects the wrong content type silently, reporting success without actually loading the image.
- Fix single-service redeploy on remote agent pulling `sha256:` images from registry — `run_container` now skips registry pull for pre-loaded images (matching the existing fix in `batch_run` for compose).

## [0.2.4] - 2026-04-26

### Fixed
- Fix "degraded" status showing for running projects — service status wasn't synced back to "running" after a container recovered. Stats endpoint now updates `project_services.status` to "running" when a container is detected as running.
- Fix compose deploy — agent's `batch_run` was pulling pre-loaded `sha256:` images from a registry before creating containers. Now skips them during pull (matching orchestrator's local compose path).
- Added image verification after upload — `POST /images/upload` now confirms the image exists in Docker after loading, returning an immediate error if the load silently failed.

## [0.2.3] - 2026-04-25

### Added
- **Node selection for compose deploys** — `l8b ship` now shows an interactive node picker when multiple nodes are online (default: "Auto" lets the server pick least-loaded). `l8b deploy --compose --node <id>` for non-interactive CI usage. Images and deploy requests now always go to the same node, fixing a mismatch that caused "project not found" errors on remote agents.

### Fixed
- Compose deploy now persists `node_id` to the projects table, making redeploys sticky to the original node (matching single-service deploy behavior)

## [0.2.2] - 2026-04-25

### Changed
- Consolidate Caddy API path matchers into `ORCHESTRATOR_API_PATHS` constant in `litebin-common/src/caddy.rs` — single source of truth used by all three config builders (master_proxy, cloudflare_dns, CaddyRouter). Install script Caddyfile templates updated to match.

## [0.2.1] - 2026-04-25

### Fixed
- Fix `/deploy/compose` returning 404 — Caddyfile and dynamic Caddy config were missing the `/deploy/*` path matcher, so compose deploy requests fell through to the dashboard instead of the orchestrator

## [0.2.0] - 2026-04-25

### Added
- **Docker Compose support** — deploy multi-service apps directly from a `docker-compose.yml`. New `compose-bollard` crate parses and validates Compose YAML, converting it to bollard Docker API configs. Compose deploy runs each service as its own container on a per-project Docker network.
- **Multi-service architecture** — projects can now run multiple containers (e.g. frontend + API + DB). New `project_services` and `project_volumes` database tables, per-project Docker networks, and full lifecycle management (start/stop/delete/recreate individual services).
- **Volume persistence** — containers can persist data across recreations and redeployments. Supports named volumes and bind mounts scoped to `projects/{id}/data/`. Managed via API, CLI, and dashboard.
- **Custom route proxy** — define custom routing rules (path-based, subdomain-based) via dashboard or CLI. Routes are applied through Caddy on the agent.
- **Waker returns 503 during wake** — waking containers now return `503 Service Unavailable` with JSON for API clients instead of a 200 spinner page, preventing SEO bots from indexing the loading state.
- **Compose variable interpolation** — `${VAR}`, `${VAR:-default}`, `${VAR:+alternate}`, `$VAR`, and `$$` syntax in compose files. Variables resolved from compose `environment` section, `.env` files, and system env.
- **CLI: `--compose` and `--service` flags** — `deploy` command auto-detects compose files and deploys as multi-service. Use `--service api --service worker` to selectively build specific services (CI-friendly, no interactive prompts).
- **CLI: object-form `build:` support** — `build: { context: ./api, dockerfile: Dockerfile.dev }` in compose files now correctly uses the specified context and Dockerfile.
- **Dashboard: service management** — view and manage individual services within a project. New modular ProjectCard components (service settings, sleep controls, redeploy, service selection).
- **Dashboard: log viewer** — improved log viewer component with better streaming and display.
- **Dashboard: volume management** — view and manage project volumes from the dashboard.
- **New documentation** — [multi-service.md](docs/topics/multi-service.md), [volumes.md](docs/topics/volumes.md), [waker.md](docs/architecture/scale-to-zero.md), [user-flows.md](docs/architecture/user-flows.md)

### Fixed
- Fix multi-service remote routing using node UUID as hostname instead of the actual node host address — remote multi-service and degraded projects now correctly resolve the node's `host` from the database.

### Changed
- Refactored dashboard ProjectCard into modular sub-components for better maintainability
- Improved agent container management for multi-service projects (waker, janitor support)
- Streamlined volume handling across orchestrator and agent
- Improved routing helpers for custom routes and multi-service networks

## [0.1.25] - 2026-04-13

### Fixed
- Fix agent Caddy self-referencing loop in cloudflare_dns mode — orchestrator pushed `{agent_ip}:443` as the upstream in the agent's Caddy config, causing it to proxy to itself instead of the app container (`litebin-{id}:{port}`). Added `container_upstream` field to `ProjectRoute` so the agent Caddy uses the correct Docker network address.

### Added
- Troubleshooting FAQ ([docs/faq.md](docs/topics/faq.md)) — common issues with mTLS certs, agent connectivity, Docker logs, and firewalls

### Changed
- Added "Further Reading" links to architecture docs and centralized doc navigation from README

## [0.1.24] - 2026-04-13

### Fixed
- Fix Cloudflare DNS records never being created — response structs (`CfListResult`, `CfSingleResult`) had incorrect nesting that didn't match the Cloudflare API format, causing all API responses to fail parsing
- Fix Cloudflare credentials not used on first settings save — credentials were saved to DB after the router hot-swap, so the hot-swap always read empty values
- Fix local node `public_ip` always `None` in route resolution — now reads from the `nodes` table instead of hardcoding `None`
- Fix agent `public_ip` being overwritten by auto-detection — dashboard-set value now takes priority, agent-reported IP only fills in when empty
- Fix deploy modal not scrollable when content overflows viewport

### Changed
- Improve Cloudflare API error messages — include HTTP status code and response body in all error logs for easier debugging
- Skip Cloudflare DNS API calls during periodic janitor checks — DNS sync only runs on actual changes (deploy, stop, delete, settings)
- Add DNS setup instructions to install script output (mode-specific: wildcard for master_proxy, two records for cloudflare_dns)
- Auto-detect server public IP during install for DNS instructions
- Change settings tab buttons (Routing Mode, Token Scope) to cyan to distinguish from action buttons
- Update documentation in README, multi-server docs, and janitor docs

## [0.1.23] - 2026-04-12

### Fixed
- Fix agent Caddy rejecting config with "on-demand TLS cannot be enabled without a permission module" — add `on_demand.permission` endpoint (`/internal/caddy-ask`) that allows subdomains of the configured domain and custom domain routes from the orchestrator
- Fix agent data not persisting across container recreations — Dockerfile was missing `WORKDIR /etc/litebin`, so registration/caddy config were written to `/data/` instead of the persistent volume at `/etc/litebin/data/`

## [0.1.22] - 2026-04-12

###Fixed
- Fix agent never routing to newly deployed containers — `run_container` and `recreate_container` now call `rebuild_local_caddy` after starting (was only done in `start_container`)

## [0.1.21] - 2026-04-12

### Fixed
- Fix agent Caddy TLS cert loading — use inline PEM (`load_pem`) instead of file paths (`load_files`), eliminating the need for certs to exist inside the Caddy container's filesystem
- Remove certs volume mount from agent Caddy container (no longer needed — certs are embedded inline in the Caddy JSON config)
- Fix `regenerate_certs` failing silently — agent cert copy was attempted before cert generation, causing abort under `set -euo pipefail`
- Fix agent Caddy failing to start on fresh install — missing `ensure_agent_network` call before creating the Caddy container
- Fix `install_agent` not writing `.version` file — first update always showed "unknown" version
- Fix title glitch stacking animation

## [0.1.20] - 2026-04-12

### Fixed
- Fix agent Caddy admin API unreachable from agent container — bind to `0.0.0.0:2019` via Caddyfile (was `localhost:2019` by default, only reachable inside the Caddy container itself)
- Preserve original Host header when proxying to remote agents over TLS — Caddy 2.11+ auto-rewrites Host to upstream address, breaking agent route matching

## [0.1.19] - 2026-04-12

### Changed
- Fix Caddy TLS transport config — use `root_ca_pem_files` instead of `trust_pool` (reverse proxy transport doesn't support `trust_pool`)
- Extract `run_agent_caddy()` function to deduplicate agent Caddy container creation in install and update flows
- Agent update now always recreates the Caddy sidecar (picks up image and config changes)

## [0.1.18] - 2026-04-12

### Changed
- Pin Caddy image to `caddy:2.11.2-alpine` across all install scripts and compose files (master + agent)

## [0.1.17] - 2026-04-12

### Added
- TLS-encrypted traffic between master and remote agent Caddys using existing mTLS PKI (agent.pem + ca.pem)
- Agent Caddy loads TLS cert on startup (base config with catch-all 502)
- Caddy config rebuild after API container start (`POST /containers/start`)
- Internal wake server on agent (port 8444, plain HTTP, Docker network only) for `cloudflare_dns` mode wake flow

### Fixed
- Fix agent Caddy upstream resolution — use Docker network container names (`litebin-{id}:{port}`) instead of `localhost:{mapped_port}` (broken when Caddy runs as a separate container)
- Fix `master_proxy` mode for remote agents — traffic now routes through agent Caddy sidecar over TLS instead of direct container port access (which was unreachable and unencrypted)
- Fix agent Caddy catch-all routing to static 502 instead of proxying to mTLS API port
- Fix `cloudflare_dns` mode agent Caddy catch-all — now uses internal wake server at `litebin-agent:8444`

## [0.1.16] - 2026-04-12

### Added
- Agent update flow (`bash -s update`) — auto-detects master vs agent, shows version diff, downloads and restarts
- Cert bundle retrieval — `bash -s certs` interactive menu to generate, regenerate, or show existing bundle without re-running master setup
- Docker network and Caddy sidecar creation in agent install, update, and cert update flows
- Agent port detection from previous container on update/cert-update (preserves custom ports)

### Fixed
- Fix `show_cert_bundle` failing when agent cert files not saved to master certs directory
- Fix master detection in update using `-d` (directory test) instead of `-f` (file test) for `docker-compose.yml`
- Fix agent cert update port detection running after container removal (always fell back to 5083)

## [0.1.15] - 2026-04-11

### Fixed
- Fix agent mTLS connection — add `subjectAltName` to agent certificate (rustls/webpki requires SAN, no CN fallback)

## [0.1.14] - 2026-04-11

### Added
- Show disk usage for stopped/sleeping projects with in-memory cache — agent only queried on cache miss (e.g. after restart)

### Fixed
- Fix orchestrator crash on startup — explicitly install rustls `ring` crypto provider before TLS init

## [0.1.13] - 2026-04-11

### Fixed
- Fix mTLS connection to agents — skip hostname verification when connecting by IP (agent certs have no IP SAN)
- Fix Add Agent wizard creating duplicate entries on connect retry, show result screen with retry button
- Add Connect button on pending_setup agent cards for retrying without re-adding

## [0.1.12] - 2026-04-11

### Fixed
- Fix cert path mismatch in `configure_multi_server`, default agent port to 5083 in dashboard, add delete confirmation modal for agents
- Use `curl -fsSL` (fail early on errors) instead of `curl -sSL` across all install scripts

## [0.1.11] - 2026-04-11

### Fixed
- Agent TLS key loading — use SEC1 parser matching `openssl ecparam` key format

## [0.1.10] - 2026-04-11

### Fixed
- Agent crash on startup — explicitly install rustls `ring` crypto provider before TLS init

## [0.1.9] - 2026-04-11

### Changed
- Landing page migrated to Vite + Tailwind CSS v4 (replaces CDN, adds HMR dev server)
- Reduced mTLS cert bundle size ~6x by replacing tar with PEM concatenation + gzip compression
- Renamed "Node" to "Agent" across install script and dashboard navigation
- Removed unnecessary prompts from agent and cert setup (master URL, node name)
- Fixed agent crash on startup due to missing rustls crypto provider (added `ring` feature)

## [0.1.8] - 2026-04-11

### Changed
- Landing page migrated to Vite + Tailwind CSS v4 (replaces CDN, adds HMR dev server)
- Reduced mTLS cert bundle size ~6x by replacing tar with PEM concatenation + gzip compression
- Renamed "Node" to "Agent" across install script and dashboard navigation
- Removed unnecessary prompts from agent and cert setup (master URL, node name)
- Fixed agent crash on startup due to missing rustls crypto provider (added `ring` feature)

## [0.1.7] - 2026-04-11

### Added
- `FLUSH_INTERVAL_SECS` env var — configurable activity tracker flush interval (default 60s), controls how often idle timestamps are written to the database

## [0.1.6] - 2026-04-10

### Added
- Traffic-based idle detection — janitor now stops only truly idle projects by tracking real HTTP requests via Caddy access logs instead of relying solely on deploy/wake timestamps
- Unified custom domain wake for both master proxy and cloudflare_dns modes via Caddy Host header rewrite
- Agent now checks `auto_start_enabled` before waking — shows "currently offline" page when disabled
- Agent Caddy config persistence (`data/caddy-config.json`) — survives restarts, used as base for local rebuilds
- Agent project metadata persistence (`data/project-meta.json`) — stores `auto_start_enabled` flags pushed by orchestrator
- `POST /internal/project-meta` endpoint on agent for receiving project metadata from orchestrator
- Sleeping custom domain routes upgraded to direct proxy on agent local wake

### Changed
- Agent waker rebuilds Caddy from persisted orchestrator config instead of building from scratch

## [0.1.4] - 2026-04-10

### Added
- `workflow_dispatch` trigger support in GitHub Actions deploy example
- CLI PATH setup instructions in quickstart guide (Linux/macOS and Windows)
- Mobile navigation menu on landing page

### Fixed
- `bash -s` typo in install commands across README and docs

## [0.1.3]

### Added
- Multi-node mTLS agent setup via `bash -s certs`
- Agent cert bundle update flow (`bash -s agent --update-certs`)
- Cloudflare DNS routing mode

### Changed
- Apps now sleep to zero after configurable idle timeout (`DEFAULT_AUTO_STOP_MINS`)

## [0.1.0]

### Added
- Initial release
- Master server setup (orchestrator + dashboard + Caddy)
- Agent (worker node) support with mTLS
- CLI (`l8b`) — `ship`, `deploy`, `login` commands
- GitHub Actions deploy action (`mtsandeep/l8bin-action`)
- Scale-to-zero: apps sleep on idle, wake on first request
- Dashboard: deploy, manage, and monitor apps
- Automatic TLS via Caddy
