---
status: not-started
---
# Master Migration

Migrate all projects off the master, transfer orchestrator state to an agent, promote that agent to master, then decommission the old master by hand.

Node-to-node migration, project duplication, and export/import bundles have already shipped and are documented in [multi-server.md](../topics/multi-server.md); this plan covers only moving the **master**.

```
Server A (master)                    Server B (agent)
┌──────────────────┐                 ┌───────────────────┐
│ orchestrator     │                 │ agent             │
│ caddy            │  ──── mTLS ───  │ agent-caddy       │
│ dashboard        │                 │ project containers│
│ (local projects) │                 │                   │
└──────────────────┘                 └───────────────────┘

Step 1: Migrate projects ──────►    (projects move A→B)      — shipped
Step 2: Migrate master data ────►   (DB, settings, files)    — this plan
Step 3: Promote agent ──────────►   (install.sh promote)     — this plan
Step 4: Decommission A (manual)                               — this plan
```

**What exists today as the manual path:** export each project as a bundle on the old master and import it on a fresh master ([Multi-server](../topics/multi-server.md)). That works but carries projects one at a time, loses node records, and requires re-adding agents. This plan makes it a single operation.

---

## Phase 1: Master Data Migration

### New Orchestrator Endpoint: `POST /admin/migrate-master`

**Request:** `{ "target_node_id": "..." }`

**Preconditions:**
- No projects on the local node (all migrated elsewhere first)
- Target agent is online
- Same architecture

**Flow:**

1. **Validate** preconditions (reject if any local projects exist)
2. **Export SQLite database** — read `data/litebin.db`, send binary to the agent's `POST /internal/migration/receive-db`
3. **Export project files** — tar the orchestrator's `projects/` directory, send to the agent's `POST /internal/migration/receive-files`. The agent should already have these files from the project migration step; this is a safety net.
4. **Export config** — send orchestrator settings (DOMAIN, routing mode, public_ip, Cloudflare creds, dashboard/poke subdomains) as JSON to the agent's `POST /internal/migration/receive-config`
5. **Return success** with a summary of what was sent

### New Agent Endpoints

| Endpoint | Receives | Stores at |
|---|---|---|
| `POST /internal/migration/receive-db` | SQLite DB as binary body | `data/migration/litebin.db` |
| `POST /internal/migration/receive-files` | tar of `projects/` | `data/migration/projects/` |
| `POST /internal/migration/receive-config` | JSON `{ domain, routing_mode, public_ip, cloudflare_api_token, cloudflare_zone_id, dashboard_subdomain, poke_subdomain, ... }` | `data/migration/config.json` |
| `GET /internal/migration/status` | — | reports which of db / files / config have been received; the promote script uses it to verify readiness |

### Key Files

- New: `orchestrator/src/routes/admin.rs` (or extend existing routes)
- Modify: `agent/src/lib.rs` (register the new internal routes next to the other `/internal/*` routes)
- New: `agent/src/routes/migration.rs`

---

## Phase 2: Agent Promote to Master

### New `install.sh promote` Mode

The user runs this on the agent's host: `./install.sh promote`

**Flow:**

1. **Verify readiness** — the agent container is running and all three migration pieces (DB, files, config) exist in the agent's data volume under `data/migration/`.
2. **Stop the agent** — `docker compose down` (agent + agent-caddy).
3. **Copy migration data** from the agent volume to the host:
   - `data/migration/litebin.db` → `{install_dir}/orchestrator/data/litebin.db`
   - `data/migration/projects/*` → `{install_dir}/projects/`
   - The agent's `projects/` directory is already on the host (bind-mounted). The promote script detects that path and either uses it directly (same install dir) or copies the migration files into the orchestrator's expected directory.
4. **Handle install directory paths** — the agent and orchestrator may live in different directories (`/opt/litebin/agent/` vs `/opt/litebin/`). Detect the agent's install dir from its compose config, then either reuse it for the orchestrator or copy/symlink `projects/`.
5. **Patch the migrated database:**

   ```sql
   -- All projects now run locally (the agent's Docker IS the master's Docker)
   UPDATE projects SET node_id = 'local';
   -- Remove all remote node records
   DELETE FROM nodes WHERE id != 'local';
   -- Reset local node
   UPDATE nodes SET name = 'Local', host = 'localhost', public_ip = '',
                    status = 'online', fail_count = 0 WHERE id = 'local';
   -- Clear stale container references (containers get new IDs on first start)
   UPDATE projects SET container_id = NULL, mapped_port = NULL, status = 'stopped';
   UPDATE project_services SET container_id = NULL, mapped_port = NULL, status = 'stopped';
   -- Invalidate all sessions (different server)
   DELETE FROM tower_sessions;
   ```

6. **Generate master config** — read `config.json`, then generate `docker-compose.yml` (master profile), `.env`, and `Caddyfile`.
7. **Generate certificates** — a new CA and server cert, as on a fresh master install. The new master is a fresh identity; any other agents need new cert bundles (same as adding a new agent).
8. **Start the master stack** — `docker compose --profile master up -d`.
9. **Clean up agent artifacts** — remove the agent data volume, config, and certs from the host; optionally prune agent images.
10. **Print next steps** — update DNS to this server's IP, verify projects, then decommission the old master.

### Key Files

- Modify: `install.sh` (add the `promote` mode, ~150 lines, reusing `install_master` logic)

---

## Phase 3: Decommission (Manual)

After promote succeeds, the user:

1. Updates the DNS A record to the new master's IP
2. Stops the old master: `docker compose --profile master down`
3. Removes old data: `docker system prune -a`
4. Removes the old install directory

---

## Open decisions

- **`.env` files.** Node-to-node migration, duplication, and import all carry `.env` inside the mTLS boundary; master migration to a trusted agent can do the same. Decide when implementing.
- **Reconnection flow.** Agents hold certs signed by the old CA. [disaster-recovery.md](disaster-recovery.md) designs `install.sh agent --reconnect` for the dead-master case — build it once and reuse it here.

---

## Verification

1. Two-node setup (same architecture): master (local) + agent, with every project migrated off the master
2. `POST /admin/migrate-master` → verify the agent receives DB, files, and config
3. SSH to the agent server, run `./install.sh promote` → verify the orchestrator starts
4. Verify projects are visible in the dashboard and can start / stop / redeploy
5. Stop the old master → verify everything still works
