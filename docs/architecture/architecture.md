# Architecture

## Overview

LiteBin is a self-hosted PaaS that runs on a single VPS or scales across multiple nodes. It deploys apps as Docker containers, sleeps them when idle, and wakes them on request.

```
Browser -> Caddy (reverse proxy, auto-TLS) -> Orchestrator (Rust)
                                                    |
                                              +----+----+
                                              |         |
                                         Dashboard  Agent(s)
                                         (React)    (Rust)
```

## Components

| Component | Technology | Role |
|---|---|---|
| **Orchestrator** | Rust (axum, bollard, sqlx) | API server, container management, routing, auth |
| **Dashboard** | React | Web UI for managing projects, nodes, and settings |
| **Agent** | Rust (axum, bollard) | Runs on worker nodes, manages containers via mTLS |
| **Caddy** | Caddy | Reverse proxy with auto-TLS, dynamic routing via admin API |
| **CLI** | Rust (`l8b`) | Build and deploy apps from your terminal |
| **Database** | SQLite (WAL mode) | Lightweight, single-file persistence |
| **GitHub Action** | Bash | CI/CD auto-deploy on push |

## Infrastructure

| Feature | Logic Location |
|---|---|
| Auth / Users | Master (SQLite + axum-login) |
| Container Ops | Worker Agent (Rust + bollard) |
| Routing | Mode A: Master Caddy. Mode B: Distributed Caddy per node |
| Wake / Sleep | Mode A: Master waker. Mode B: Agent waker (autonomous) |
| DNS | Mode A: wildcard A record. Mode B: Cloudflare per-project A records |
| Agent config | Pushed from orchestrator over mTLS, no env vars needed |
| Node setup | Two-step: create node (pending) -> connect (health + push config -> online) |

## Routing Modes

### Mode A: Master Proxy (default)

All traffic flows through the master. Caddy proxies unknown subdomains to the orchestrator's wake handler. Remote agent traffic is encrypted with TLS (CA-verified) over the agent Caddy sidecar.

```
Browser -> Cloudflare (wildcard) -> Master Caddy --TLS--> Agent Caddy -> Container
```

**Note:** Master sees 2x bandwidth (proxies both directions). For high-traffic workloads, consider Cloudflare DNS mode.

### Mode B: Cloudflare DNS

DNS points directly to agent nodes. Each agent runs its own Caddy and handles wake locally. Works even when the master is down.

```
Browser -> Cloudflare (per-project A record) -> Agent IP -> Agent Caddy -> Agent waker
```

Hot-swappable from the dashboard. All agents must be reachable for Mode B.

See [multi-server.md](../topics/multi-server.md) for the full multi-server guide including bandwidth comparisons and manual DNS setup.

## Sleep & Wake

### Activity Tracking

The orchestrator tracks real HTTP traffic to update `last_active_at` in the database, so the janitor only stops truly idle projects — not ones actively serving requests.

**How it works:**

1. Caddy is configured with JSON access logs to stdout (`encoder.format: "json"`, `"logs": {}` on each server)
2. A background task tails the Caddy container's Docker log stream (`docker logs --follow`)
3. Each log line is parsed as JSON; `request.host` is extracted into a `HashSet` (deduped)
4. Every 60 seconds, the batch of unique hosts is flushed — one `UPDATE` query updates `last_active_at` for all matching running projects
5. Dashboard/poke hosts are filtered out; both subdomains (`myapp.l8b.in`) and custom domains (`app.example.com`) are matched

**Agent nodes** (Mode B): The agent tails its local Caddy logs and sends the batch to the orchestrator via `POST /internal/heartbeat` (HMAC-signed, same pattern as wake-report). The orchestrator handles the DB update for all nodes.

```
Mode A:  Caddy stdout → Docker stream → orchestrator tailer → DB UPDATE
Mode B:  Agent-Caddy stdout → Docker stream → agent tailer → HMAC POST → orchestrator → DB UPDATE
```

Memory overhead is minimal (~10-15 KB) — it's a single async task with a streaming reader and a small HashSet that resets every 60s.

### Janitor (background task)

Runs on a configurable interval (default: 5 min). Stops idle containers that haven't received traffic within their timeout threshold (default: 15 min). See [scale-to-zero.md](scale-to-zero.md) for the detailed flow.

### Waker (forward-auth handler)

When a request hits a sleeping app:

1. Check `auto_start_enabled` — if disabled, show "currently offline" page (503, no Retry-After)
2. Start the container in the background (single-flight dedup) and hold the request
3. Wait for the app to accept connections (readiness probe, up to 60s)
4. Serve the app's own response in that one request — or, past the hold budget, a waiting page whose JS long-polls and performs a single reload; API clients get `503 + Retry-After`

In Mode B, the agent handles this autonomously using only the Docker API — no master or database needed.

See [scale-to-zero.md](scale-to-zero.md) for detailed wake-on-request flow diagrams.

### Custom Domain Wake

Sleeping custom domain wakes work identically in both modes via Caddy Host header rewrite. The orchestrator encodes sleeping custom domain routes with `host_rewrite` on `ProjectRoute` — Caddy rewrites the Host header from `app.example.com` to `myapp.l8b.in` before proxying to the local waker. The waker code is unchanged — it just extracts the subdomain.

### User-Facing Error Pages

All waker responses use consistent HTML templates (same in both modes):

| Page | Status | Shown when |
|---|---|---|
| Loading | 503 + `Retry-After: 5` | Container is being started; the page long-polls and reloads once it answers |
| Error | 503 | Container failed to start (30s auto-retry) |
| Offline | 503 | `auto_start_enabled` is disabled |
| Not Found | 404 | Project doesn't exist or was removed |

## Agent Independence (Mode B)

After one successful orchestrator push, an agent can operate fully independently:

| Capability | Works without master? |
|---|---|
| Wake sleeping containers (subdomain) | Yes |
| Wake sleeping containers (custom domain) | Yes — Host rewrite in persisted Caddy config |
| Route traffic to running containers | Yes — local Caddy rebuild from persisted config |
| Check `auto_start_enabled` before waking | Yes — project metadata persisted locally |
| Serve traffic after restart | Yes — persisted Caddy config + project metadata loaded on startup |
| Issue/renew TLS certificates | Yes — on-demand TLS asks the agent's own `/internal/caddy-ask` (loopback); Caddy then obtains the cert from Let's Encrypt directly. No master contact |
| Add new custom domains | No — done through dashboard (runs on orchestrator) |

### Agent Persistence

The agent persists three files to `data/` for restart resilience:

| File | Content | Updated by |
|---|---|---|
| `agent-state.json` | Node registration (node_id, secret, domain, wake_report_url, heartbeat_url) | `/internal/register` |
| `caddy-config.json` | Last orchestrator-pushed Caddy JSON config | `/caddy/sync` |
| `project-meta.json` | Per project: auto-start flag, background flag, granted capabilities, default resource limits, path routes | `/internal/project-meta` |

### Caddy Config Merge (Agent Local Wake)

After waking a container, the agent rebuilds Caddy locally starting from the persisted orchestrator config as a base:

1. Take all non-catch-all routes from persisted config (sleeping custom domains, TLS config)
2. Add/update running container routes from Docker API (correct ports)
3. Upgrade sleeping custom domain routes for just-woken containers to direct proxy (no Host rewrite)
4. Append catch-all `*.{domain}` → agent wake handler
5. Push to Caddy + save updated config

### Project Metadata Push

The orchestrator pushes per-project metadata to agents via `POST /internal/project-meta`: the auto-start flag, whether the project is a background worker, its granted capabilities, the default resource limits, and path routes. Pushed on two triggers:

1. **Route sync** — covers deploy, stop, start, custom domain changes
2. **Settings toggle** — immediate push when `auto_start_enabled` is changed in dashboard

## Image Upload

Built images are shipped to a node as a **chunked, resumable** upload (16 MiB chunks). The client asks the master where to upload (`POST /images/upload-target`), then chunks the tar to `{base}/{token}/{status|chunk/{i}|commit}`. A dropped chunk is resent; uploads resume from the chunks the server already confirmed (across retries, re-mints, and client restarts). Each request carries the payload's SHA-256 (`x-payload-sha256`), and staging is named by that hash and the chunk size, so only chunks of the same content are resumed. A session expires 90 minutes after its last chunk (24 hours at most). Three destinations share one protocol:

| Mode | When | Client talks to | Stages on | Loads on |
|---|---|---|---|---|
| **Local** | target node is the master | master | master | master Docker |
| **Relay** | remote node, via master | master | master | agent (master streams assembled tar at commit) |
| **Direct** | remote node with a public IP | **agent `:443`** | agent | agent Docker |

- **Local / Relay** use the master's `/images/upload/{token}/…` endpoints; the master mints the token.
- **Direct** skips the master relay entirely — bytes go straight from the client to the agent. The agent mints the token (`POST /internal/mint-upload-token` over mTLS) and serves `/__l8b_upload/{token}/…` on a loopback listener reached by the agent's Caddy. This is the default for remote nodes with a public IP; the CLI prompts `Direct to agent (recommended) / Relay via master` (or `--upload direct|relay|auto` in CI).

**Direct-upload TLS** — the client connects to the node's raw IP, but the agent cert is issued for `SAN=DNS:agent` (no IP SAN), and Caddy selects certs by SNI. So:
- The agent ensures its own cert is in Caddy's `load_pem` (served for SNI=`agent`).
- The client connects using hostname `agent`, pinned to the node's IP via reqwest `resolve` — so it sends SNI=`agent` — and trusts the litebin CA with hostname verification skipped (same posture as master↔agent mTLS).
- No new certs, DNS, subdomain, or install step.

This keeps remote-agent deploys from crossing the master↔agent link twice (e.g. client near an agent but far from the master), and preserves agent autonomy: a direct upload + the agent's own TLS issuance mean a deploy to a reachable agent doesn't depend on the master staying up.

## Network

```
Host
+-- litebin-network (shared management + single-service apps)
|   +-- orchestrator (5080, internal only)
|   +-- dashboard (internal only)
|   +-- caddy (80/443)
|   +-- app-1 (internal only)
|   +-- app-2 (internal only)
|   +-- agent (5083)
+-- litebin-{project_id} (per-project, multi-service)
    +-- service-a (internal only)
    +-- service-b (internal only)
```

All management services share a single Docker bridge network (`litebin-network`). Single-service app containers also join this network. Multi-service projects get their own per-project bridge network (`litebin-{project_id}`).

## mTLS & Container Hardening

Orchestrator ↔ agent traffic is mutually authenticated TLS (both sides verify the certificate chain, no HTTP fallback), and app containers run with dropped capabilities, `no-new-privileges`, resource limits, and isolated networks. The full cert tree, capability list, and hardening table live in [security.md](../topics/security.md) — the single home for that detail.

## Database Schema

### `nodes`

| Column | Type | Description |
|---|---|---|
| id | TEXT PK | e.g. `local`, `node-eu-1` |
| name | TEXT | Human-friendly label |
| host | TEXT | IP or hostname |
| public_ip | TEXT | Public IP address |
| agent_port | INTEGER | Host port the agent API is published on (installer default 5083 → container 8443) |
| agent_secret | TEXT | Per-node HMAC secret for agent → master wake/heartbeat |
| region | TEXT | Optional metadata |
| status | TEXT | `online`, `offline`, `pending_setup`, `decommissioned` |
| total_memory | INTEGER | Bytes, reported by agent |
| total_cpu | REAL | Cores, reported by agent |
| available_memory | INTEGER | Bytes free, reported by agent |
| container_count | INTEGER | Number of containers running |
| disk_total | INTEGER | Disk space in bytes |
| disk_free | INTEGER | Disk free in bytes |
| architecture | TEXT | e.g. `linux/arm64` |
| version | TEXT | Agent version |
| protocol_version | INTEGER | Agent wire-protocol version |
| backup_capable | INTEGER | 1 once a project backup has succeeded on this node |
| last_seen_at | INTEGER | Unix timestamp of last heartbeat |
| fail_count | INTEGER | Consecutive missed heartbeats (>= 3 -> offline) |
| created_at | INTEGER | |
| updated_at | INTEGER | |

### `projects`

| Column | Type | Description |
|---|---|---|
| id | TEXT PK | Project ID, used as subdomain |
| user_id | TEXT FK | Owner |
| name | TEXT | Human-readable project name |
| description | TEXT | Project description |
| image | TEXT | Container image reference (nullable) |
| internal_port | INTEGER | App's listening port (nullable) |
| mapped_port | INTEGER | Host-mapped port (assigned at runtime) |
| container_id | TEXT | Docker container ID |
| node_id | TEXT FK | Which node this runs on |
| status | TEXT | `pending`, `unconfigured`, `deploying`, `starting`, `running`, `stopped`, `stopping`, `importing`, `migrating`, `exporting`, `error`, `degraded`, `completed` |
| volumes | TEXT | Volume configuration |
| service_count | INTEGER DEFAULT 1 | Number of services (multi-service) |
| service_summary | TEXT | Summary of services |
| last_active_at | INTEGER | Unix timestamp of last request |
| auto_stop_enabled | INTEGER | Janitor may stop when idle |
| auto_stop_timeout_mins | INTEGER | Idle threshold (default: 15) |
| auto_start_enabled | INTEGER | Waker may cold-start on visit |
| custom_domain | TEXT | Optional custom domain |
| cmd | TEXT | Custom container command |
| memory_limit_mb | INTEGER | Per-project memory limit |
| cpu_limit | REAL | Per-project CPU limit |
| created_at | INTEGER | |
| updated_at | INTEGER | |

The table lists the core columns. Additional tables: `users`, `tower_sessions`, `device_codes`, `deploy_tokens`, `registries`, `settings`, `dns_records`, `project_services`, `project_volumes`, `project_routes`, `project_capabilities`, `project_github_config`, `github_connection`, `github_installations`, `demo_config`, `demo_sessions`, `demo_baseline_volumes`, `backup_points`, `image_layers`, `node_layers`.

See [security.md](../topics/security.md) for the full security architecture and threat model.

## Further Reading

- [Multi-Service Architecture](../topics/multi-service.md) — per-project networks, dependency levels, internal routing, health checks
- [Multi-Server Setup](../topics/multi-server.md) — adding agents, routing modes, certificate architecture, bandwidth comparison
- [Design Decisions](decisions.md) — why Rust, Caddy, SQLite, Docker (not K8s), scale-to-zero, mTLS
- [Failure Model](failure-model.md) — how every component handles failures, degradation, and recovery
- [Troubleshooting FAQ](../topics/faq.md) — common issues with mTLS certs, agent connectivity, Docker logs, firewalls
- [Scale-to-Zero](scale-to-zero.md) — wake-on-request and idle auto-stop flows
- [Security](../topics/security.md) — threat model and hardening details
- [User Flows](user-flows.md) — all user-triggerable scenarios and their current status
