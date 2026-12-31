# Multi-Server Setup

LiteBin supports running across multiple servers (nodes). One server acts as the **master** (orchestrator + dashboard + Caddy), and additional servers run as **agents** (worker nodes). Apps are deployed as Docker containers on any node.

## Prerequisites

- A master server set up via `curl -fsSL https://l8b.in | bash`
- One or more agent servers (any Linux box — the installer sets up Docker if it's missing)
- A cert bundle from the master (printed by the master installer's *Multi-server certs* step; `bash -s certs` shows it again) — used for mTLS between master and agents

## Adding an Agent

```bash
# On the agent server:
curl -fsSL https://l8b.in | bash -s agent
```

The installer prompts for:

| Prompt | Description | Default |
|--------|-------------|---------|
| Agent API port | Host port the master uses to reach this agent | `5083` |
| Cert bundle | The base64 bundle printed by the master. To show it again, run the installer on the master with `certs --show-bundle` | — |

This installs the agent binary, unpacks the cert bundle, and starts:
- **Agent app** — API server on container port 8443 (mTLS, orchestrator-only); the installer publishes it on host port **5083**
- **Agent Caddy sidecar** — Reverse proxy on ports 80/443 (handles app traffic)

Register the node on the master: **Dashboard → Nodes → Add Node** — enter a name and the worker's IP (the install command is shown there, pinned to the master's version), then click **Add agent** to verify and register the agent.

### Regenerating certificates

Re-run the certs command on the master. This invalidates all existing agent connections — update each agent afterward:

```bash
# On the master
curl -fsSL https://l8b.in | bash -s certs

# On each agent — prompts for the new cert bundle
curl -fsSL https://l8b.in | bash -s agent --update-certs
```

## Routing Modes

LiteBin has two routing modes, swappable from the dashboard. They differ in how user traffic reaches apps on remote agents.

### Master Proxy (default)

All traffic flows through the master server. Users hit the master Caddy, which proxies to the correct agent.

```
User → Master Caddy → (TLS, CA-verified) → Agent Caddy → Container
```

- DNS: Single wildcard `*.{domain}` A record pointing to master IP
- Master Caddy handles TLS termination for user connections
- Master Caddy connects to agent Caddy over TLS using mTLS PKI (agent.pem for server, ca.pem for verification)
- Agent Caddy routes to containers via Docker network (`litebin-{id}:{port}`)

**Trade-off: bandwidth** — the master sees 2x app traffic (downloads from agent, uploads to user). For high-traffic apps, consider Cloudflare DNS mode.

### Cloudflare DNS

DNS points directly to the agent server. Each agent handles its own traffic independently.

```
User → Cloudflare (per-project A record) → Agent IP → Agent Caddy → Container
```

- DNS: Per-project A records managed via Cloudflare API (automatic)
- Agent Caddy handles TLS via on-demand cert provisioning (Caddy auto-provisions certs via Let's Encrypt, with permission check via `/internal/caddy-ask`). A deploy requests the certificate ahead of the first visit: at the build for an app already on the agent, and once the server receives the deploy for a new one. A new custom domain follows when the app runs
- Master bandwidth: zero for app traffic
- Works even if master goes down (agent serves from persisted config)

**Trade-off: Cloudflare dependency** — requires a Cloudflare account with API access and zone management.

## How It Works Without Either Mode

If you're not using master proxy or Cloudflare DNS, you can still run agents by pointing DNS directly to agent IPs manually:

1. Create an A record for each project subdomain pointing to the agent's public IP
2. The agent Caddy sidecar listens on 80/443 and handles the subdomain
3. Caddy auto-provisions TLS via Let's Encrypt (on-demand TLS)

This is essentially what Cloudflare DNS mode automates — the manual version requires you to manage DNS records yourself.

Limitations of manual DNS without Cloudflare:
- No automatic DNS record management
- On-demand TLS uses the agent's own `/internal/caddy-ask` permission endpoint (Docker network only) — it needs no contact with the master
- Custom domains need manual DNS setup per domain

## Agent Independence

After initial registration and config push from the orchestrator, an agent can operate independently:

| Capability | Works without master? |
|---|---|
| Wake sleeping containers | Yes |
| Route traffic to running containers | Yes |
| Serve after agent restart | Yes (persisted config) |
| Serve after Docker/host restart | Yes |
| Issue new TLS certificates | Yes (certs are cached in Caddy's data volume; new/renewal uses agent's own `/internal/caddy-ask` permission endpoint) |
| Deploy new apps | No (needs orchestrator API) |
| Manage custom domains | No (needs dashboard) |

## Where Project Files Live (Master vs Node)

Every project has a directory on the master at `projects/<id>/`, containing `compose.yaml`, `.env` for local projects, and any project files. The **master's `compose.yaml` is the source of truth**:

- Deploy and redeploy write the resolved compose file to the master (`Remove host ports` rewrites it to container-only mappings before saving).
- On a remote node, start and recreate send that file to the agent, which writes it into the node's project directory before starting containers.
- Import, migrate, duplicate, and export carry the compose file along, so the master keeps its copy.
- The dashboard's compose viewer reads the master copy, with structured secret values redacted.

Edits made only on a node are therefore overwritten on the next start/recreate. `.env` files are node-local; the dashboard's **Environment** view reads them from the node (values write-only).

## Communication Paths

```
                    mTLS (port 5083)
Orchestrator ←------------------------→ Agent API
   (API, heartbeats,              (container ops,
    config push)                   wake reports)

                    HTTPS (port 443)
Master Caddy ←--------------------→ Agent Caddy
   (app traffic proxy,         (routes to containers
    TLS with CA verification)    via Docker network)

                    HTTP (port 8444, internal)
Agent Caddy ←------------------------→ Agent API
   (wake trigger for               (starts container, holds
    sleeping containers)            the request until ready)
```

- **Port 5083 → 8443 (mTLS)**: Orchestrator ↔ Agent API only (host 5083 maps to the agent container's 8443). Requires client certificate signed by the Root CA. Never handles user traffic. Open 5083 in the OS/cloud firewall.
- **Port 80/443 (HTTPS)**: User-facing traffic. In master_proxy mode, master Caddy proxies to agent Caddy here.
- **Port 8444 (HTTP, internal only)**: Agent Caddy ↔ Agent wake handler and on-demand TLS permission endpoint. Plain HTTP, no TLS — only reachable from the Docker network, not exposed on the host. Serves two purposes:
  1. Wake trigger for sleeping containers (cloudflare_dns mode)
  2. On-demand TLS permission check via `/internal/caddy-ask` — returns 200 for the subdomain of a project registered on this node and for hosts with a route in the current config, 403 otherwise

## Request Flow (Master Proxy Mode)

Understanding the full request lifecycle is important for debugging. Here's what happens from deploy to serving traffic.

### Deploy Flow

```
Dashboard → Orchestrator API → mTLS (5083) → Agent API → Docker
                                                     ↓
                                              Container starts
                                                     ↓
                                              Agent rebuilds local Caddy
                                              (adds route: host → container)
                                                     ↓
                                              Orchestrator syncs master Caddy
                                              (adds route: host → agent_ip:443)
```

1. User deploys via dashboard/CLI → orchestrator sends `POST /containers/run` to agent over mTLS (port 5083)
2. Agent pulls image, creates and starts the container on `litebin-network`
3. Agent calls `rebuild_local_caddy()` — lists all running containers, builds Caddy JSON with routes + inline TLS cert (via `load_pem`), pushes to agent Caddy's admin API
4. Orchestrator syncs routes to master Caddy — adds route for `{project_id}.{domain}` → `{agent_ip}:443` with TLS transport (CA-verified)

### Normal Request (App Running)

```
User → DNS ({id}.{domain} → master IP)
     → Master Caddy (TLS termination)
     → matches route for {id}.{domain}
     → proxies to agent_ip:443 (TLS, server_name=agent, CA-verified)
     → Agent Caddy matches host header
     → proxies to litebin-{id}:{port} (Docker network)
     → Container responds
```

Key details:
- Master Caddy configures TLS transport with `root_ca_pem_files: ["/certs/ca.pem"]` and `server_name: "agent"` to match the agent cert's SAN (`DNS:agent`)
- Master Caddy preserves the original `Host` header (`{http.request.host}`) so the agent Caddy can match the correct project
- Agent Caddy routes to containers using Docker DNS names (`litebin-{project_id}:{internal_port}`), not `localhost` — this works because both the Caddy sidecar and project containers share `litebin-network`

### Sleeping App Wake Flow

```
User → Master Caddy → agent_ip:443 → Agent Caddy (no matching route)
                                        → returns 502
     ← Master Caddy catches 502 via handle_response
     → falls back to orchestrator waker
     → Orchestrator holds the request, sends mTLS request to agent (start container)
     → Agent starts container, waits for the app to accept connections,
       rebuilds local Caddy, reports wake to orchestrator
     → Orchestrator syncs master Caddy routes
     → Held request: the app's response, proxied through the agent's Caddy
```

Key details:
- Agent Caddy's catch-all route returns a **static 502** (not a proxy) — this triggers master Caddy's `handle_response` for 502/503/504 status codes, which falls back to the orchestrator waker
- The orchestrator proxies remote held requests through the agent's Caddy itself (`build_remote_proxy_client`: CA-verified TLS, SNI `agent`, connection pinned to the node, original Host header preserved) — the same transport master Caddy uses for app traffic
- The agent's `/containers/start` and `/containers/recreate` don't respond until the app accepts connections (readiness probe), so "wake succeeded" means "ready to serve"
- Only when the node, certs, or agent are unreachable does the visitor get the waiting page; its long-poll triggers one reload through the synced master Caddy → agent Caddy route

## Certificate Architecture

```
Root CA (ca.pem) — generated once on master, trusted by all parties
├── Master identity (server.pem + server-key.pem) — orchestrator → agent connections
├── Agent identity (agent.pem + agent-key.pem) — used two ways:
│   ├── Agent API TLS on container port 8443, published as host 5083 (loaded from /certs/ volume mount)
│   └── Agent Caddy TLS (embedded inline via load_pem in Caddy JSON)
└── All certs are ECDSA P-256, 10-year validity, agent SAN=DNS:agent
```

How certs are used:

| Component | Cert Files | How Loaded |
|---|---|---|
| Agent API (Axum, container port 8443 / host 5083) | `/certs/agent.pem` + `/certs/agent-key.pem` + `/certs/ca.pem` | File read at startup from volume mount |
| Agent Caddy (port 443) | Same agent.pem + agent-key.pem | Embedded inline in Caddy JSON via `load_pem` (pushed via admin API) |
| Orchestrator → agent | `/certs/server.pem` + key (orchestrator); `/certs/ca.pem` to verify agent | mTLS from orchestrator; Caddy may also reference `ca.pem` via `root_ca_pem_files` |

The agent Caddy does **not** need certs mounted as files — the agent reads them from its own `/certs/` volume and embeds the PEM content directly in the Caddy JSON config. This avoids issues with cert file paths inside different containers.

### On-Demand TLS (Cloudflare DNS / Manual DNS modes)

In modes where users hit the agent Caddy directly, the agent cert alone isn't enough — the agent needs valid TLS certs for each project subdomain (e.g. `myapp.l8b.in`). Caddy provisions these automatically via on-demand TLS:

```
User → Agent Caddy (SNI=myapp.l8b.in)
     → No matching cert in load_pem (agent cert has SAN=agent, not *.l8b.in)
     → On-demand TLS triggers
     → Caddy calls permission endpoint: GET http://litebin-agent:8444/internal/caddy-ask?domain=myapp.l8b.in
     → Permission check: is myapp.l8b.in the subdomain of a project on this node? → Yes → 200 OK
     → Caddy provisions cert via ACME (Let's Encrypt, HTTP-01 challenge on port 80)
     → Cert cached, served for future requests
```

| Domain type | Permission check | Allowed? |
|---|---|---|
| `{project_id}.{domain}` | Subdomain of a project registered on this node (background workers excluded) | Yes |
| Custom domain (e.g. `app.mycompany.com`) | Has a route in current Caddy config (pushed by orchestrator) | Yes |
| Arbitrary domain | Neither check passes | No |

In master_proxy mode, on-demand TLS is never triggered — all connections arrive with `SNI=agent` which matches the static cert.

## Container Startup Order (Agent)

The startup order matters for the agent to successfully push its config:

1. **Agent Caddy sidecar** starts first (via `run_agent_caddy`)
   - Loads initial Caddyfile: admin on a private Unix socket, catch-all 502 on `:80`
   - No TLS yet — TLS is added when the agent pushes the full config

2. **Agent app** starts second (via `run_agent_container`)
   - Reads cert PEM files from `/certs/` volume
   - Connects to the agent Caddy admin API over the socket in the shared `litebin-agent-caddy-admin` volume
   - Pushes base config with TLS cert (`load_pem`) + catch-all 502 on `:80` and `:443`
   - If persisted config exists (from previous run), pushes that instead

Both containers must be on `litebin-network` so Caddy can reach the agent (`litebin-agent:8444`). The install script calls `ensure_agent_network` before creating either container.

## Bandwidth Comparison

| Mode | Master bandwidth | Agent bandwidth | DNS requirement |
|---|---|---|---|
| Master Proxy | 2x (proxy in+out) | 1x (normal) | Wildcard A record |
| Cloudflare DNS | 0x | 1x (normal) | Per-project A record (auto) |
| Manual DNS | 0x | 1x (normal) | Per-project A record (manual) |

"1x" means the agent handles one copy of the request/response. "2x" means the master proxies both directions, seeing every byte twice.

## Public IP Resolution

Both master and agent auto-detect their public IP at startup by querying external services (ipify, AWS checkip, icanhazip). This IP is used for DNS records in `cloudflare_dns` mode and for agent reachability.

### Master

| Priority | Source | When |
|---|---|---|
| 1 | `PUBLIC_IP` env var | Set manually (e.g. behind NAT) |
| 2 | Auto-detection | Startup, if env var is empty |

The detected value is stored in the `nodes` table as the "local" node. Update via Dashboard > Settings or set `PUBLIC_IP` in `.env` and restart.

### Agent

| Priority | Source | When |
|---|---|---|
| 1 | Dashboard value (DB) | Set manually via Nodes page — **never overwritten** |
| 2 | `AGENT_PUBLIC_IP` env var | Set in agent's `.env` (e.g. behind NAT) |
| 3 | Auto-detection | Agent startup, if env var is empty |

The agent reports its IP in every `/health` response. The orchestrator only writes it to the DB if the current value is empty — a dashboard-set value always takes priority. If the agent is behind NAT, set its IP via the dashboard or `AGENT_PUBLIC_IP` in the agent's `.env`.

## Setup Checklist

### Master Proxy Mode
1. Set up master server
2. Add agents via dashboard or `bash -s agent`
3. Set `ROUTING_MODE=master_proxy` (default)
4. Ensure wildcard DNS `*.{domain}` → master IP
5. Ensure `PUBLIC_IP` is set correctly (auto-detected at startup, or set manually if behind NAT)

### Cloudflare DNS Mode
1. Set up master server
2. Add agents via dashboard or `bash -s agent`
3. Set `ROUTING_MODE=cloudflare_dns`
4. Set `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ZONE_ID` in master `.env`
5. Ensure `PUBLIC_IP` is set correctly (auto-detected at startup, or set manually in `.env` if behind NAT)
6. Create DNS-only A records for `{DASHBOARD_SUBDOMAIN}.{domain}` and `{POKE_SUBDOMAIN}.{domain}` pointing to master IP (needed to reach the dashboard; the DNS sync keeps them current afterwards)
7. Do NOT create a wildcard (`*`) record — app subdomains are managed automatically via the Cloudflare API
8. Ensure all agents are reachable from the internet on port 80/443

### Manual DNS Mode
1. Set up master server
2. Add agents via dashboard or `bash -s agent`
3. Use either routing mode (master_proxy is simpler)
4. For direct-to-agent: create A records manually for each project subdomain
5. Ensure agent ports 80/443 are open on the firewall

---

## Moving a Project to Another Node (Migration)

Migration moves a project between nodes of the **same** master — for rebalancing, server upgrades, or getting projects off the master. Dashboard: project settings → **Migrate to node** → pick the target. API:

```
POST /projects/{id}/migrate   { "target_node_id": "<node>", "migrate_volumes": true }
                             → 202 { message, warnings[], status: "migrating" }
```

There is no CLI command. The project shows as **Migrating** until the background job finishes; reconciliation leaves it alone meanwhile.

**What happens, in order:**

1. Stop the project on the source node.
2. Transfer the project directory — `compose.yaml`, metadata, `.env`, and relative bind-mount data.
3. Transfer named volumes, if `migrate_volumes` is set.
4. Transfer uploaded `sha256:` images (docker save → load). Registry images are never transferred; the target pulls them.
5. Remove the source containers, network, and project directory. **Source volumes are left in place.**
6. Point the project at the target node and clear its container state.
7. Start it on the target, then refresh agent metadata and rebuild routes.

**Rules:**

- The target must be online and different from the source; the project must not be deploying, migrating, exporting, or stopping (`409`).
- `migrate_volumes` defaults to `false` in the API; the dashboard's **Move volume data** checkbox is on by default. With it off, named volumes start empty on the target.
- **Cross-architecture moves** with uploaded `sha256:` images are rejected (`400`) — redeploy from source on the target instead. With registry images they are allowed with a warning: the images must be multi-arch.
- A volume that fails to transfer is **skipped** — the orchestrator logs it and the migration continues, so that volume starts empty on the target. Check the orchestrator log after migrating a project with several volumes. Any other failure stops the migration and marks the project `error`.
- The 202 response lists `warnings` for data that does not travel: anonymous volume mounts (name them in compose to persist), absolute bind mounts (their data stays on the source server), and raw host ports (which will bind on the target node).
- `.env` travels inside the project directory.
- In `master_proxy` mode Caddy is rebuilt from the database; in Cloudflare DNS mode the project's A record is re-pointed at the target's IP. With manual DNS, re-point the records yourself.

**Limits:** each transfer is a single tar stream over the mTLS channel with no resume — a failed transfer starts over — and is bounded by a 30-minute per-request timeout. That makes the practical ceiling roughly 20 GB on a 100 Mbps link (more on faster links). The project is stopped for the whole transfer, so large volumes mean noticeable downtime.

## Duplicating a Project

Duplication creates an independent copy — a staging twin, a template project, or a snapshot before a risky change — and never touches the source. Dashboard: project settings → **Duplicate…**. API:

```
POST /projects/{id}/duplicate
  { "new_id": "my-app-staging", "name": "My App (staging)", "target_node_id": "<node>",
    "copy_volumes": true, "include_env": true, "start_after": true }
```

- `new_id` defaults to `{id}-copy`; a taken id gets a numeric suffix. The new project's subdomain follows the new id.
- `target_node_id` defaults to the source's node — a same-node copy is allowed.
- `copy_volumes`, `include_env`, and `start_after` all default to `true`. A duplicate is meant to be runnable, so `.env` is carried unless you turn it off.
- Architecture rules match migration: cross-arch with uploaded images is rejected; cross-arch with registry images warns. Raw host ports produce a warning — the copy binds the same host port(s) on its node.

## Moving Projects to Another Master (Export / Import)

Projects move between independent LiteBin masters as a carried file — no
connectivity or trust between the servers is needed. The bundle is also a
full (cold) project backup.

1. On the **source** master: project settings → **Export bundle…** (or
   `POST /projects/{id}/export`). The project stops briefly for a consistent
   snapshot and restarts; the bundle lands in the server's `exports/` folder
   (`~/litebin/exports/{id}-{date}.l8b.tar.gz`) and is also downloadable from
   the dashboard.
2. Copy it over, e.g. `scp app.l8b.tar.gz target:~/litebin/imports/`
   (any file in the target's `imports/` folder works; the dashboard's
   *Import from bundle* page lists them).
3. On the **target** master: *Import from bundle* (archive icon in the
   toolbar) or plain API:

```bash
curl -X POST https://target/imports -H 'Content-Type: application/json' \
  -d '{"file":"app.l8b.tar.gz","target_node_id":"local"}'
```

Also accepts `new_id` (taken ids get a `-2` suffix), `name`, `description`,
`include_env`, `include_volumes`, `start_after_import`, `delete_after_import`.
4. Repeat per project, then decommission the old master.

Export toggles: `include_volumes` (named-volume data), `include_env`
(`.env` secrets), `include_images` (uploaded `sha256:` images — registry
images are never bundled; they pull at import). Skipping images makes the
bundle tiny metadata for re-homes where the target node already has the
image; import refuses the bundle when an unbundled image is missing on a
local target (warning on agent targets, surfacing at start).

Notes: the project keeps its id (new subdomain under the target's domain) —
set the old URL as a custom domain if you need it preserved. The bundle
carries the project's custom domain and path/alias routes (claimed on import
unless another project already holds them); re-point the custom domain's DNS
at the new master. Deploy tokens and GitHub links do not transfer; re-link
them on the target. `.env` travels inside the bundle unless excluded at
export — treat the file as a secret. Same-node staging copies without any
bundle: project settings → **Duplicate…** (see above).

**Encryption:** pass `age_recipient` (an `age1…` public key) and the archive
is encrypted as it is written, landing as `{id}-{date}.l8b.tar.gz.age`.
Decrypt it before import.

**Bundle format (flat, manifest v4):** one gzip'd tar — `manifest.json` (the
project's durable settings, services, volumes, routes, capabilities, and
image list), then flat `project/`, `volumes/<name>/`, and `images/` trees,
then `manifest.footer.json` with a SHA-256 and size for each tree. Import
accepts this format only. Details: [Image layers](image-layers.md).

**API:** `POST /projects/{id}/export` takes `include_env`, `include_volumes`,
`include_images` (all default true) and optional `age_recipient`; it returns
202 and runs as a job polled at `GET /exports/jobs/{id}`. `GET /exports`
lists finished bundles, `GET /exports/{file}` downloads one,
`DELETE /exports/{file}` removes one. On the target, `POST /imports` imports
a file already in `imports/`, `POST /imports/upload` streams one up, and
`GET /imports` lists what is waiting.

---

## Further Reading

- [Architecture](../architecture/architecture.md) — full system overview, component responsibilities, database schema
- [Design Decisions](../architecture/decisions.md) — why these routing modes exist and the tradeoffs
- [Failure Model](../architecture/failure-model.md) — how failures are handled in each routing mode
- [Scale-to-Zero](../architecture/scale-to-zero.md) — wake-on-request and idle auto-stop flows, both modes
- [Security](security.md) — threat model and mTLS architecture
- [Troubleshooting FAQ](faq.md) — common issues with mTLS certs, agent connectivity, firewalls
