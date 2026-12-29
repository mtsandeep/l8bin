# Security

## Threat Model

LiteBin runs many app containers on shared infrastructure. Apps are treated as untrusted — they may be compromised via CVEs, supply-chain attacks, or misconfiguration. Each app must be isolated from other apps and from the host. The primary threats:

| Threat | Source | Impact |
|---|---|---|
| Container escape | Compromised app container | Access to host, other containers, Docker socket |
| Privilege escalation | Malicious image / app code | Root access within container, potential host access |
| Lateral movement | Compromised app → agent/orchestrator | Control over all deployed apps on the node |
| Network interception | Unencrypted master ↔ agent traffic | Credential theft, MITM attacks |
| Unauthorized deploys | Exposed orchestrator API | Arbitrary container deployment |
| Resource exhaustion | Malicious or buggy app | DoS — consume all host CPU/RAM/disk |

---

## Authentication

**Implementation:** Session-based auth via `axum-login` + `tower-sessions` (SQLite-backed).

| Mechanism | Use Case | Details |
|---|---|---|
| Password login | Dashboard access | `bcrypt` hashing |
| Session cookies | Browser sessions | SQLite-backed, Secure flag in production |
| Deploy tokens | CLI / CI/CD | SHA-256 hashed in DB, scoped per-project or global, optional expiry |

The deploy endpoint supports two-tier auth: session cookie checked first, then `Authorization: Bearer <token>` fallback. Unauthenticated endpoints are rate-limited per IP (`orchestrator/src/rate_limit.rs`): login 10/min, device-flow start 5/min, device-flow poll 30/min, with a cap on pending pairing codes — see [ai-native.md](ai-native.md).

### Password recovery

There is no in-app "forgot password" flow (no email infrastructure is assumed). Operators recover from a forgotten admin password with the out-of-band CLI:

```bash
docker exec -it litebin-orchestrator /app/litebin-orchestrator reset-password
```

Replace `litebin-orchestrator` if your deployment uses a custom container name (the default comes from `container_name` in `docker-compose.yml`).

The command prompts for a username and a new password (hidden input), then writes a fresh bcrypt hash to the `users` table using the same code path as the live `change_password` endpoint.

**Why this is not a security hole:**

- The handler runs as an early branch in `main()` before the HTTP server starts. No route is registered, no socket is opened — it is unreachable from the network.
- Invoking it requires `docker exec` on the orchestrator container, which is the same trust level as direct filesystem/DB access. An attacker with that access can already read or modify the SQLite DB directly.
- Resetting the password also invalidates all existing sessions for that user, because `session_auth_hash` is derived from `password_hash`.

This matches the model used by other self-hosted tools (out-of-band CLI for password recovery).

### First-run setup

A fresh server has no admin account, and the first one can only be created with a one-time **setup code**: until an account exists, `POST /auth/register` answers `403` without it. A bot or a bystander that finds the dashboard cannot claim the server.

- **Issuing.** The orchestrator creates a code at startup when no account exists and logs it once (`docker compose logs orchestrator`). To print a fresh one on the server: `docker compose exec -T orchestrator /app/litebin-orchestrator setup-code` — `key=value` lines on stdout, and it invalidates the earlier code. Once any account exists it issues nothing.
- **Storage.** 20 characters (~99 bits) from an unambiguous alphabet, stored only as a SHA-256 hash in the `settings` table and deleted when the first account is created. It can be typed by hand and is matched case-insensitively.
- **Setup link.** The installer ends every install with `https://l8bin.<domain>/?setup_code=<code>`. It opens the usual "create admin account" form with the code filled in, and the person picks their own username and password. The link only creates that one account and stops working once it exists.
- **Agent-driven installs.** When the installer's output is captured, it prints no password and no token. The agent relays the link; the MCP `setup` tool folds the code into its approval link (`{"server", "setup_code"}`), so the owner creates the account and approves the agent in one browser visit. The agent ends up holding only the token the owner approved, at the scope shown on the approval page.

**Creating the account from a terminal.** `litebin-orchestrator create-admin` makes an `admin` account with a generated 24-character password, printed once as `key=value` lines on stdout (human notes go to stderr); only a bcrypt hash is stored. Same trust model as `reset-password` — argv-only, no route, requires `docker exec` on the box — plus the same rule as `/auth/register`: the `users` table must be empty, so a re-run reports `status=exists` and never adds a second admin. The installer wraps it for a person at a terminal: `--create-admin` (`-CreateAdmin` on Windows), or the closing question of an interactive install. Because it prints a password it only runs when the output is a terminal; with captured output (agents, CI, logs) it is skipped and the setup link is printed instead. That check guards against accidents — it is not a boundary: anyone who can run it already has root on the box and can reset any password.

### Domain-expiry recovery

The same out-of-band mechanism recovers the platform domain when it expires and the dashboard becomes unreachable: `litebin-orchestrator set-domain <domain>` persists a new domain into the settings DB (re-registering online agents best-effort) and a restart rebuilds all routing from it. The installer wraps it: `curl -fsSL https://l8b.in | sudo bash -s set-domain <new-domain>`. With the API still reachable, `l8b platform domain set <domain>` (admin scope) runs the full dashboard-equivalent job instead. Same trust model as `reset-password` — argv-only, no route, requires `docker exec` on the box.

---

## Network Isolation

All app containers join `litebin-network` for single-service, or per-project `litebin-{project_id}` networks for multi-service.

```
Host
├── litebin-network (management + tenant workloads; per-project litebin-{project_id} for multi-service)
│   ├── orchestrator (5080)
│   ├── dashboard (internal only)
│   ├── caddy (80/443)
│   ├── app-1 (port 50001)
│   └── app-2 (port 50002)
└── agent (5083 → 8443 internal)
```

### Caddy admin API

Caddy's admin API has no authentication: whoever reaches it controls every route, including the dashboard's. Caddy shares networks with app containers, so the API listens on a Unix socket instead of a port. The socket lives in a volume (`caddy-admin`, or `litebin-agent-caddy-admin` on agents) that only Caddy and the orchestrator or agent mount.

If the admin URL is ever set to an `http://` address, LiteBin logs a warning at startup, because app containers can then reach the API.

### Orchestrator proxy trust (`X-LiteBin-Proxy`)

Because the orchestrator joins app networks to wake and proxy sleeping containers, app containers can technically reach `litebin-orchestrator:5080`. To prevent direct callers from bypassing rate limits or spoofing `Host:` headers into the waker:

- At first startup, the orchestrator generates a random 32-byte secret, stores it in the `settings` table (`proxy_secret`) so orchestrator restarts keep Caddy working, and configures Caddy to overwrite the `X-LiteBin-Proxy` header on every `reverse_proxy` route pointing to `litebin-orchestrator:<port>`. `proxy_url()` strips `X-LiteBin-Proxy` before forwarding any request upstream, so app containers never receive it.
- Because Caddy's admin API is on a private Unix socket, app containers cannot read the secret.
- **Rate limiting** (`POST /auth/login`, `/auth/device/start`, `/auth/device/token`) trusts the last `X-Forwarded-For` entry **only** when `X-LiteBin-Proxy` matches (constant-time). Otherwise, `X-Forwarded-For` is ignored and attempts are limited by the TCP peer IP.
- **Waker routing** (`waker_intercept` and fallback wake handling) rejects non-platform `Host:` requests without a valid `X-LiteBin-Proxy` header (`403 Forbidden`), so containers cannot wake or proxy into other projects (including isolated multi-service compose networks) via the orchestrator.

**Rotating the secret.** It never changes on its own. If it may have leaked (database backups contain it), delete it and restart the orchestrator, which creates a new one:

```bash
docker stop litebin-orchestrator
docker run --rm --volumes-from litebin-orchestrator alpine sh -c \
  "apk add -q sqlite && sqlite3 /app/data/litebin.db \"DELETE FROM settings WHERE key='proxy_secret'\""
docker start litebin-orchestrator
```

The rotation is done once the orchestrator logs `startup route sync complete`. Do not restart Caddy: it would lose its app routes until the next sync.

Note that this protects the **orchestrator**, not single-service app-to-app traffic:
- **Multi-service compose projects** each run on their own `litebin-{project_id}` bridge network and cannot reach each other directly.
- **Single-service apps** share `litebin-network` (so `http://litebin-<project_id>:<port>` works directly between them). For strict tenant-to-tenant isolation on a Linux host, pair this with `DOCKER-USER` firewall rules.

---

## mTLS (Master ↔ Agent)

Mutual TLS using `rustls` + `WebPkiClientVerifier`. No HTTP fallback — mTLS is mandatory.

- Orchestrator authenticates with `server.pem` / `server-key.pem` when it connects to an agent
- Every agent terminates TLS on port 5083 with the same `agent.pem` / `agent-key.pem` (`CN=agent`, `SAN=DNS:agent`)
- Both sides verify the peer chain against the same Root CA
- Certs are ECDSA P-256 (production installer), valid for 10 years
- Per-node identity for agent → master callbacks uses `agent_secret` (HMAC), not a unique TLS cert

```
Root CA (self-signed, ECDSA P-256)
├── Master identity (server.pem) — orchestrator → agent connections
└── Shared agent identity (agent.pem) — agent API on port 5083 (same on every agent)
```

Production installs distribute the same agent cert bundle to every worker via `bash -s certs`. That keeps setup simple; a compromised agent key can impersonate the shared agent TLS identity (other agent hosts are not automatically owned). Agent → master wake/heartbeat still require that node's unique `agent_secret`.

---

## Container Hardening

| Control | Value |
|---|---|
| `cap_drop` | `ALL` |
| `cap_add` | `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID`, `SETGID`, `SETUID`, `NET_BIND_SERVICE`, `KILL` |
| `security_opt` | `no-new-privileges` |
| `pids_limit` | 4096 |
| `log_config` | max-size 10m, max-file 3 |
| `memory` | 1 GiB default (256 MiB on hosts with under 1 GiB RAM), per-project override |
| `nano_cpus` | 1.0 cores default (0.5 on those hosts), per-project override |
| `network_mode` | Managed project bridge by default; approved background services may use `host` |
| `restart_policy` | `no` (orchestrator manages lifecycle) |

### Capability strategy

All 14 default Linux capabilities are dropped, then 8 are added back for app compatibility. `no-new-privileges` ensures these cannot be escalated further.

| Capability | Reason |
|---|---|
| `CHOWN` | Frameworks and build tools need to change file ownership |
| `DAC_OVERRIDE` | Apps need to read/write files they don't own |
| `FOWNER` | Required for `chmod`/`chown` on files not owned by the caller (PHP/Apache entrypoints, log rotation) |
| `FSETID` | Required to set the sticky bit on directories (e.g. `chmod 1777 /tmp`) — needed by many image entrypoints during initialization |
| `SETGID` | Required by many runtimes and package managers |
| `SETUID` | Required by many frameworks for user switching |
| `NET_BIND_SERVICE` | Some apps bind to privileged ports |
| `KILL` | Process management within the container |

`FOWNER` and `FSETID` were added because a large class of PHP/Apache-style image entrypoints run `chmod 1777 /tmp` during init, which requires `FSETID`. Neither capability enables container escape or lateral movement — they only affect operations *inside* the container's own filesystem namespace.

Capabilities still blocked (not added back): `CAP_NET_RAW` (no packet sniffing or ARP spoofing of neighbor containers), `CAP_SYS_ADMIN`, `CAP_SYS_PTRACE`, `CAP_SYS_MODULE`, `CAP_NET_ADMIN`, `CAP_DAC_READ_SEARCH`, and others. These are the capabilities that enable container escape or cross-app attack paths.

---

## Agent Security

Master → agent API auth is mTLS (shared agent identity + master identity):

- mTLS is mandatory (agent fails to start without certs)
- All agents use the same CA-signed agent identity on port 5083; peers must present the master identity or the handshake fails
- Agent port (5083) is open to all IPs — mTLS is the auth layer, not firewall rules
- Config is pushed from orchestrator over mTLS via `POST /internal/register` (includes per-node `agent_secret`), no secrets in agent env vars
- Agent → master wake/heartbeat use HMAC-SHA256 with that node's `agent_secret` (see [Wake-Report Endpoint](#wake-report-endpoint))

---

## Docker Socket

Both orchestrator and agent mount `/var/run/docker.sock`. This is required for container management. The risk is mitigated by:

- App containers are on isolated networks with no Docker socket access
- Agent requires mTLS for all connections
- Orchestrator requires session or deploy token auth
- App containers have restricted capabilities

### Project capabilities

Risky workload features require explicit grants stored in `project_capabilities`:

- `docker-observe` — injects a managed HAProxy sidecar with an endpoint-allowlisted, read-only Docker API policy (never raw `docker.sock`)
- `host-network` — runs an approved background service in the host network namespace
- `raw-ports` — publishes explicit `HOST:CONTAINER` Compose ports on the host

Deployments may *request* capabilities; only the user can *grant* them (dashboard validation step, Settings → Capabilities, or `l8b deploy --grant-capability`). Un-granted requirements block the deploy unless the user grants, defers (staged; start blocked), or resolves them (host ports can be removed). Starting a project with un-granted requirements is refused — no silent degraded runs. Full semantics: [capability reference](capabilities.md). `network_mode: host` requires `host-network`; privileged mode remains unsupported.

Docker socket declarations are always removed, including mounts marked `:ro`; filesystem read-only mode does not restrict Docker API operations. With `docker-observe`, HAProxy forwards only `GET`/`HEAD` requests for daemon info, version, events, container listing, container inspect, container stats, and container logs. The requesting service receives `DOCKER_HOST`; other project services do not. The proxy pools its backend socket connections (`http-reuse always`, at most 16 idle) so observer clients that open a fresh connection per request do not churn a new daemon socket connection for every API call.

Observation is host-wide. Responses can include container metadata, environment values, and logs from other projects on the node. LiteBin does not expose mutating Docker API access.

Host networking is restricted to background projects using a Linux Docker engine in rootful mode. Compose `ports` and custom networks cannot be combined with it. The workload shares the Docker host network, so it can reach host-bound services and its listeners bind directly on that network. LiteBin's capability drops, `no-new-privileges`, resource limits, and log limits still apply.

When a host-network service also uses `docker-observe`, the HAProxy sidecar remains on an isolated bridge and is published only to a Docker-assigned loopback port. LiteBin injects `DOCKER_HOST=tcp://127.0.0.1:<port>` into that approved service; the proxy is never bound to a non-loopback host address.

---

## Wake-Report Endpoint

Agent → orchestrator wake reports use two security layers:

1. **Poke subdomain** — `poke.{domain}` only proxies `/internal/*` paths, all others return 404
2. **HMAC-SHA256 signing** — requests include `X-Agent-Id`, `X-Agent-Timestamp`, `X-Agent-Signature` headers. Signature is `HMAC-SHA256(agent_secret, timestamp + "\n" + node_id)`. Constant-time comparison, 5-minute replay protection.

---

## Resource Limits

| Resource | Default | Per-project | Config |
|---|---|---|---|
| Memory | 1 GiB (256 MiB on hosts with under 1 GiB RAM) | Yes | Platform default in Settings; `memory_limit_mb` in deploy request |
| CPU | 1.0 cores (0.5 on those hosts) | Yes | Platform default in Settings; `cpu_limit` in deploy request |
| Processes | 4096 | No | `pids_limit` |
| Auto-stop | 15 min idle | Yes | `auto_stop_timeout_mins` per project |

---

## Further Reading

- [Installing External Apps Safely](installing-external-apps.md) — the operator-facing companion to this page: reviewing third-party compose files, default containment, node hygiene
- [Architecture](../architecture/architecture.md) — full system overview, network topology, database schema
- [Design Decisions](../architecture/decisions.md) — why mTLS over other auth approaches, why Docker hardening choices
- [Failure Model](../architecture/failure-model.md) — how security-related failures (cert mismatch, agent unreachable) are handled
- [Multi-Server Setup](multi-server.md) — certificate architecture, mTLS setup, on-demand TLS
