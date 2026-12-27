# Importing Existing Containers

Adopt Docker containers that are already running on a server into LiteBin — without redeploying them and without downtime. Scan detects non-LiteBin containers (local node or any agent node), groups them, and imports each group as a project: DB rows, managed naming, networking, and routing are set up around the running containers, which are never stopped or recreated. Admin scope.

Typical use: you already run things with `docker compose` on a box and want LiteBin to manage them (URLs, auto-stop, logs, env) instead of starting over.

## Scan

`GET /scan` lists foreign containers — anything not named `litebin-*`/`l8b-*` and not carrying the `litebin.project_id` or `litebin.sidecar` label. `node_id=local` scans the master's Docker, a specific node id scans that agent, `all` (default) fans out to every online node in parallel. Per-node errors degrade to an empty result, they never fail the request.

Containers are grouped by their Compose project label (`com.docker.compose.project`); containers without one each form their own single-container group. For every group the scan reports:

- the containers (service name, image, state, published ports, volumes — with resolved absolute bind paths)
- whether the original `compose.yaml`/`docker-compose.yml` and a `.env` still exist next to it on that host
- whether images look **local** (built, not from a registry) — importable, but a future redeploy can't re-pull them
- a suggested project id (sanitized group name) and a suggested public service (the container with the lowest internal port that has a host binding)

## Import

`POST /scan/import` adopts selected groups. Per group:

1. **Safety guard** — any bind mount exposing the Docker socket rejects the whole group (redeploy it from a sanitized compose file instead).
2. **Project rows** — a project (status `Importing` → derived once done) and one service row per container, recording the live container ids.
3. **Compose resolution** (compose groups) — the original file is preferred, read from the host (over the agent for remote nodes); if it's gone, a minimal compose is reconstructed from Docker inspect (warning surfaced). Relative bind mounts (`./…`) are rewritten to absolute host paths and `build:` sections are replaced with the running image.
4. **Docker work, in place** — each container is **renamed live** (`litebin-{id}` / `litebin-{id}.{service}`, zero downtime), the managed network `litebin-{id}` is created and attached (existing networks stay attached — nothing is disconnected), and the orchestrator/agent joins the network so it can proxy.
5. **Files — copied, never moved** — LiteBin writes its own `projects/{id}/` with the resolved `compose.yaml` and, if one existed next to the original, its `.env` (a placeholder `.env` otherwise — container env vars are not extracted). The original compose directory is left untouched, and app data stays put: bind mounts keep pointing at their original absolute paths, volumes keep their names.
6. **Routing** — the project gets its `{project_id}.{domain}` subdomain (or a custom domain set afterwards); host port bindings keep working as before.

The review step in the dashboard lets you set the project id, name/description, which service is public, and allow raw host ports before importing.

### What changes vs. what stays

| | |
|---|---|
| Changes | container names, an extra network attachment, LiteBin DB rows + routing + project dir |
| Stays | image, env vars inside containers, original volumes (names and bind paths), other networks, Compose labels, host port bindings |

Two consequences worth knowing: the old `docker compose` project can no longer manage the containers by name (they're renamed out of its convention), and container env vars are **not** extracted — only a `.env` file found next to the original compose travels over, so check env in the dashboard after importing.

## Rollback: undo an import

Imports are reversible because the import itself is additive: rename containers, attach a network, copy files, write rows. **Undo import** reverses exactly that — containers are **renamed back to their pre-import names (never stopped)**, the managed network and the copied `projects/{id}/` directory are removed, and the project rows are deleted. Volumes, host port bindings, other networks, and the original compose directory were never touched and stay as they are.

- `POST /projects/{id}/undo-import` (admin scope). In the dashboard: the **Undo import** button on the import results step, and the undo icon on a project card while it is available.
- Undo is offered only **before the first redeploy**: the rows record the adopted container id at import time, and a redeploy recreates containers (new ids) — at that point deleting the project is the only removal. A 409 explains this if it's attempted anyway.
- Changes made in LiteBin after the import (edited compose/env, settings) are discarded with the rows; the containers keep running with their current runtime state under their original names.
- **Hard failures during import roll back automatically**: if no container of a group could be adopted (agent unreachable, network creation failed, every rename failed), the partial state is undone and the group is reported as failed — no half-imported project is left behind. Partial success (some containers adopted, warnings for the rest) keeps the project and offers undo.

## Idle sleep after import

Imported projects follow the platform default: **auto-stop after 15 idle minutes, wake on the next request**. The idle clock starts at import (a fresh `last_active_at` is recorded), so nothing stops immediately — but a project nobody visits will sleep after the timeout, which surprises ex-Compose users whose services ran 24/7. The import review form has a **Sleep when idle** toggle per project (default on) for exactly that case; it can also be changed later from the project's settings.

## Failures & limits

- **Id collisions** are rejected up front (existing project, or duplicates within one batch).
- **Docker-side failures never fail an import by themselves** — they surface as per-project warnings (e.g. one container that couldn't be renamed is skipped and stays foreign; it remains visible on the next scan). Only a total failure of a group's Docker work triggers the automatic rollback above.
- Stopped containers import fine (nothing is restarted); they show their real state once the periodic Docker reconcile runs (local node).

## Import history

Every adoption is recorded (`import_history` table, one row per project id, surviving undo and project deletion). The import screen shows a **Previous imports** list — project, node, date, and state:

- **Undo available** — the adopted containers are still the live ones; one click reverts (see below).
- **Redeployed — undo unavailable** — a redeploy recreated the containers, so renaming back is no longer possible (the button disappears; deleting the project is the removal path).
- **Undone / Project deleted** — terminal states, kept for the record.

`GET /scan/imports` (admin scope) returns the same list for API consumers.

## Dashboard flow

**Scan & Import** lives at `/manage/import`, reachable from the home page's empty state, the Nodes page header, and a per-node button that pre-filters the scan to that node. Four steps: scan → select groups (socket-exposing groups are blocked from selection) → review ids and options behind an explicit **"What this import will do"** panel and confirmation (renames, network attach, what stays, the idle-sleep default, and the per-project **Sleep when idle** toggle) → results with per-project warnings and an **Undo import** button. Groups whose compose file or `.env` was found on disk are marked, so you know whether the stored compose is the original or a reconstruction.

## API (admin scope)

```
GET  /scan?node_id=local|all|{node}   -- foreign container groups per node
POST /scan/import                     -- adopt groups; each echoes its scan entry back
                                      -- with your choices filled in:
                                      -- { groups: [{ node_id, project_id, group_key,
                                      --  containers[], deploy_type, compose_file_found,
                                      --  env_file_found, compose_working_dir?,
                                      --  public_service?, setup_routing, name?, description?,
                                      --  auto_stop? (default true) }] }

POST /projects/{id}/undo-import      -- rename containers back (never stopped),
                                      -- drop the managed network + project dir + rows

GET  /scan/imports                    -- import history with undo availability
```

Related: [multi-server.md](multi-server.md) (agents carry scan/import for their node), [multi-service.md](multi-service.md) (the stored compose drives later deploys).
