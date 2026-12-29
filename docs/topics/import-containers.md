# Importing Existing Containers

Adopt Docker containers that are already running on a server into LiteBin — without redeploying them and without downtime. Scan detects non-LiteBin containers (local node or any agent node), groups them, and imports each group as a project: DB rows, managed naming, networking, and routing are set up around the running containers, which are never stopped or recreated. Admin scope.

Typical use: you already run things with `docker compose` on a box and want LiteBin to manage them (URLs, auto-stop, logs, env) instead of starting over.

## Scan

`GET /scan` lists foreign containers — anything not named `litebin-*`/`l8b-*` and not carrying the `litebin.project_id` or `litebin.sidecar` label. `node_id=local` scans the master's Docker, a specific node id scans that agent, `all` (default) fans out to every online node in parallel. Per-node errors degrade to an empty result, they never fail the request.

Containers are grouped by their Compose project label (`com.docker.compose.project`); containers without one each form their own single-container group. For every group the scan reports:

- the containers (service name, image, state, published ports, volumes — named Docker volumes by name, binds with resolved absolute host paths)
- whether the original `compose.yaml`/`docker-compose.yml` and a `.env` can be read on that host — directly, or through a read-only helper container when LiteBin itself runs in a container that can't see the path
- whether images look **local** (built, not from a registry) — importable, but a future redeploy can't re-pull them
- a suggested project id (sanitized group name) and a suggested public service (the container with the lowest internal port that has a host binding)

## Import

`POST /scan/import` adopts selected groups. Per group:

1. **Safety guard** — any bind mount exposing the Docker socket rejects the whole group (redeploy it from a sanitized compose file instead).
2. **Project rows** — a project (status `Importing` → derived once done) and one service row per container, recording the live container ids.
3. **Compose resolution** (compose groups) — the original file is preferred, read from the host: directly when the path is visible to LiteBin, otherwise through a short-lived read-only helper container that bind-mounts the compose directory over the docker socket (remote nodes do the same inside the agent); if it can't be read, a minimal compose is reconstructed from Docker inspect (warning surfaced) and the group is marked **converted to compose** on the review screen. Relative bind mounts (`./…`) are rewritten to absolute host paths and `build:` sections are replaced with the running image. **Single-container groups are always stored as a reconstructed Compose project**: the generated `compose.yaml` carries the container's image, ports and volumes, plus its restart policy, `network_mode: host`, and the settings that differ from the image's own config — user-set env, labels, and an overridden command/entrypoint (image-provided values re-apply from the image on every recreate, so pinning them would override newer images with stale copies). A `--network host` container imports as a **background project** (it listens directly on the host, so there is no subdomain) and requires the **Host networking** capability — the review screen shows the toggle and the import refuses to run without it. Other `--network` modes (custom networks, `container:…`) and exotic flags (`--user`, `--sysctls`, `--privileged`…) are not representable: those containers recreate on the managed bridge with LiteBin's defaults — the import review lists exactly which of these each container uses before you commit.
4. **Docker work, in place** — each container is **renamed live** (`litebin-{id}` / `litebin-{id}.{service}`, zero downtime), the managed network `litebin-{id}` is created and attached (existing networks stay attached — nothing is disconnected), and the orchestrator/agent joins the network so it can proxy.
5. **Files — copied, never moved** — LiteBin writes its own `projects/{id}/` with the resolved `compose.yaml` and, if one existed next to the original, its `.env` (a placeholder `.env` otherwise — compose-project env vars are not extracted; a single container's env is baked into its generated `compose.yaml`). The original compose directory is left untouched, and app data stays put: bind mounts keep pointing at their original absolute paths, volumes keep their names.
6. **Routing** — the project gets its `{project_id}.{domain}` subdomain (or a custom domain set afterwards); host port bindings keep working as before.

The review step in the dashboard lets you set the project id, name/description, which service is public, allow raw host ports or host networking (capabilities are granted server-side with the import), and sleep-when-idle before importing.

### What changes vs. what stays

| | |
|---|---|
| Changes | container names, an extra network attachment, LiteBin DB rows + routing + project dir |
| Kept exactly | image, env vars inside containers, original volumes (names and bind paths), other networks, Compose labels, host port bindings |
| Converted to compose | for reconstructed groups (docker run containers, or a compose group whose file is unreachable): the stored `compose.yaml` is generated from the running containers, and any `docker run` setting it doesn't carry — `--privileged`, `--sysctls`, `--user`, custom networks, healthchecks… — recreates with LiteBin's defaults. Every reconstructed group carries the label on the import review; the scan lists exactly which settings each container uses, per service. |

Two consequences worth knowing: the old `docker compose` project can no longer manage the containers by name (they're renamed out of its convention), and for compose groups container env vars are **not** extracted — only a `.env` file found next to the original compose travels over, so check env in the dashboard after importing. A single container has no compose file to copy, so LiteBin generates one: it is imported as a **Compose project** with its runtime env baked into the generated `compose.yaml` (undo works the same way, until the first redeploy).

## Rollback: undo an import

Imports are reversible because the import itself is additive: rename containers, attach a network, copy files, write rows. **Undo import** reverses exactly that — containers are **renamed back to their pre-import names (never stopped)**, the managed network and the copied `projects/{id}/` directory are removed, and the project rows are deleted. Volumes, host port bindings, other networks, and the original compose directory were never touched and stay as they are.

- `POST /projects/{id}/undo-import` (admin scope). In the dashboard: the **Undo import** button on the import results step, and the undo icon on a project card while it is available.
- Undo is offered only **before the first redeploy**: the rows record the adopted container id at import time, and a redeploy recreates containers (new ids) — at that point deleting the project is the only removal. A 409 explains this if it's attempted anyway.
- Changes made in LiteBin after the import (edited compose/env, settings) are discarded with the rows; the containers keep running with their current runtime state under their original names.
- **Hard failures during import roll back automatically**: if no container of a group could be adopted (agent unreachable, network creation failed, every rename failed), the partial state is undone and the group is reported as failed — no half-imported project is left behind. One exception: if the rollback cannot reach the node, the partial project is deliberately left in place so its renamed containers stay managed — undo the import or delete the project once the node is back. Partial success (some containers adopted, warnings for the rest) keeps the project and offers undo.

## Recreate consent (Docker socket mounts)

Containers whose host mounts expose the Docker daemon socket cannot be adopted in place — a running container's bind mounts are immutable, and LiteBin refuses to manage raw socket access. Instead of blocking the whole group, the import screen marks these services **"requires restart & recreate"** with the reason on each item, and the group shows a **needs confirmation** chip. Checking the consent box ("Import all and recreate the marked services") makes the group importable in one shot:

- Flagged services are stopped and their originals removed, then recreated from the stored compose with the socket bind stripped, `DOCKER_HOST` pointing at LiteBin's read-only proxy (the `docker-observe` capability is granted as part of the consent), and all LiteBin policies applied immediately.
- Their runtime env (docker inspect) is captured before removal and baked into the stored compose — compose-declared keys win — so a `docker run -e` service keeps its configuration.
- Everything else in the group is adopted live as usual.
- **These groups cannot be undone** (the originals no longer exist) — delete is the exit. The import history shows them as such.

The API keeps the safe default: socket groups are rejected unless the request passes `allow_recreate`. There is deliberately no per-service skip — a skipped service would be orphaned (unmanageable by its renamed-out compose project) and would silently lose connectivity to its siblings at their first redeploy.

## The first redeploy

Adopted containers keep running exactly as they were — LiteBin's create-time policies (capability allowlist, `no-new-privileges`, pids limit, log rotation, Caddy ingress instead of published ports) apply only to containers LiteBin *creates*. The **first redeploy/recreate** is therefore the transition point:

- All policies take effect, and **undo ends** (the adopted containers no longer exist to rename back).
- The import review's **"What changes on the first redeploy"** card (`POST /scan/preview`) shows the full compatibility findings beforehand — same report a compose deploy produces.
- **Adopted volumes keep their original names and data**: the stored compose references each volume by its real Docker name (compose scopes spec sources — `pgdata` in the original file is the volume `{project}_pgdata` on the node) and carries `x-litebin: { adopted-volumes: [...] }`, so named volumes mount verbatim across recreates and redeploys instead of being re-scoped to empty `litebin_{project}_*` volumes. Redeploys submitted without the block (from the CLI repo or a dashboard paste) inherit it from the previously stored compose — renaming a volume to a brand-new name in a redeploy intentionally starts a fresh scoped volume (the original data stays in the untouched adopted volume).
- **Deleting an imported project keeps your data by default**: the delete modal lists every volume with a checkbox — LiteBin-managed volumes pre-checked, adopted volumes (original names) and anonymous imported volumes unchecked, absolute binds shown as never removed. Only the checked list is deleted, so `docker compose up` on the original directory reattaches whatever you kept.

## Idle sleep after import

Imported projects follow the platform default: **auto-stop after 15 idle minutes, wake on the next request**. The idle clock starts at import (a fresh `last_active_at` is recorded), so nothing stops immediately — but a project nobody visits will sleep after the timeout, which surprises ex-Compose users whose services ran 24/7. The import review form has a **Sleep when idle** toggle per project (default on) for exactly that case; it can also be changed later from the project's settings.

## Failures & limits

- **Id collisions** are rejected up front (existing project, or duplicates within one batch).
- **Docker-side failures never fail an import by themselves** — they surface as per-project warnings (e.g. one container that couldn't be renamed is skipped and stays foreign; it remains visible on the next scan). Only a total failure of a group's Docker work triggers the automatic rollback above.
- Stopped containers import fine (nothing is restarted); they show their real state once the periodic Docker reconcile runs (local node).
- **Locally-built images** (`build:` at scan time, or a local-only tag) import and keep running, but LiteBin cannot re-pull them — a redeploy relies on the image still existing on the node. The import result includes a warning for each such image.
- **A compose directory deleted after its containers started** reads as empty (the daemon auto-creates the helper's mount target), so the group imports as **converted to compose** — the reconstruction from Docker inspect is used instead of the (gone) original file.

## Import history

Every adoption is recorded (`import_history` table, one row per project id, surviving undo and project deletion). The import screen shows a **Previous imports** list — project, node, date, and state:

- **Undo available** — the adopted containers are still the live ones; one click reverts (see below).
- **Redeployed — undo unavailable** — a redeploy recreated the containers, so renaming back is no longer possible (the button disappears; deleting the project is the removal path).
- **Undone / Project deleted** — terminal states, kept for the record; a project-deleted entry can be removed from the list with the trash icon.

`GET /scan/imports` (admin scope) returns the same list for API consumers; `DELETE /scan/imports/{project_id}` removes one entry (allowed only when its project was deleted).

## Dashboard flow

**Scan & Import** lives at `/manage/import`, reachable from the home page's empty state, the Nodes page header, and a per-node button that pre-filters the scan to that node. Four steps: scan → select groups (socket-exposing groups need an explicit restart-and-recreate confirmation before they can be enabled) → review ids and options behind an explicit **"What this import will do"** panel and confirmation (renames, network attach, what stays, the idle-sleep default, and the per-project **Sleep when idle** toggle) → results with per-project warnings and an **Undo import** button. Groups storing the original file are unmarked apart from a `.env` chip when one was read; every group stored as a reconstruction is marked **converted to compose**, with the per-service notes inside.

## API (admin scope)

```
GET  /scan?node_id=local|all|{node}   -- foreign container groups per node
POST /scan/import                     -- adopt groups; each echoes its scan entry back
                                      -- with your choices filled in:
                                      -- { groups: [{ node_id, project_id, group_key,
                                      --  containers[], deploy_type, compose_file_found,
                                      --  env_file_found, compose_working_dir?,
                                      --  public_service?, setup_routing, name?, description?,
                                      --  auto_stop? (default true), allow_recreate? (default false),
                                      --  capabilities?: ["raw-ports", "host-network"] }] }

POST /projects/{id}/undo-import      -- rename containers back (never stopped),
                                      -- drop the managed network + project dir + rows

GET  /scan/imports                    -- import history with undo availability

POST /scan/preview                    -- resolve the compose an import would
                                      -- store + compatibility findings (no
                                      -- mutations; safe to call repeatedly)
                                      -- accepts allow_recreate for env bake
```

Related: [multi-server.md](multi-server.md) (agents carry scan/import for their node), [multi-service.md](multi-service.md) (the stored compose drives later deploys).
