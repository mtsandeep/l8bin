# Multi-Service Architecture

How LiteBin handles docker-compose projects with multiple containers — per-project networking, internal routing, dependency-ordered startup, and health checks.

---

## Overview

LiteBin supports both single-service (one container) and multi-service (docker-compose with multiple containers) projects. Multi-service projects get their own isolated Docker network, level-by-level startup respecting `depends_on`, and direct container routing via Caddy (same as single-service).

All running projects — single and multi-service — get direct Caddy→container routes. If the container is down, Caddy's `handle_response` catches the 502/503/504 and falls back to the orchestrator for auto-wake. This avoids proxying every request through the orchestrator, which would break WebSocket, gRPC, SSE, and other non-HTTP protocols.

---

## Compose compatibility and capabilities

LiteBin does not run `docker compose up`. It parses Compose YAML, maps supported fields through Bollard, and applies its own networking/security policy. Before deploy, `POST /compose/validate` returns a structured report:

- **supported** — applied as written
- **translated** — kept but remapped (e.g. public ports → Caddy ingress, docker.sock → restricted proxy)
- **overridden** — replaced by LiteBin policy (container names, logging, security opts)
- **permission_required** — needs an explicit project capability grant
- **unsupported** — blocks deploy until the file is changed (e.g. privileged mode or incompatible host-network options)

### Capabilities

| Id | Meaning |
|---|---|
| `docker-observe` | Read host-wide container metadata through LiteBin's endpoint-allowlisted proxy |
| `host-network` | Run a background service in the Linux host network namespace |
| `raw-ports` | Publish explicit `HOST:CONTAINER` Compose ports directly on the host |

Grants are stored in `project_capabilities`. Approve them from:

- Dashboard Deploy New App → **Parse and validate** step
- Dashboard project Settings → **Capabilities**
- CLI: interactive `l8b ship` prompt, or repeatable `l8b deploy --grant-capability`

Docker socket mounts are always stripped, even when declared read-only. Approved requesting services receive `DOCKER_HOST`; the managed HAProxy sidecar permits only read-only observation endpoints. It does not filter results by project, so responses may expose host-wide metadata, environment values, and logs. Mutating Docker access is unavailable.

`network_mode: host` is available only to background projects using a Linux Docker engine in rootful mode and requires `host-network`. Such services cannot declare Compose `ports` or custom networks. Their listeners bind directly on the Docker host network. When combined with `docker-observe`, LiteBin keeps HAProxy bridged and exposes it only through a Docker-assigned `127.0.0.1` port.

### Compose field support

Top-level keys recognized by LiteBin: `version`, `name`, `services`, `volumes`, `networks`, `configs`, `secrets`, `x-litebin` (import metadata — `adopted-volumes` mounts those volumes verbatim, never re-scoped or deleted). Unknown top-level keys or unknown service fields fail validation (`unsupported`).

#### Supported service fields

`image`, `build`, `command`, `entrypoint`, `working_dir`, `user`, `environment`, `labels`, `ports`, `depends_on`, `volumes`, `healthcheck`, `shm_size`, `tmpfs`, `read_only`, `extra_hosts`, `memory`, `cpus`, `cap_add`, `cap_drop`, `stdin_open`, `tty`, `restart`.

#### Unsupported (blocks deploy)

These are deliberate, loud blocks — dropping them silently would change the app's security posture or break it at runtime in confusing ways. (Everything else unrecognized is a soft `ignored` — see [Compose Parsing](#compose-parsing) below.)

| Field | Why it's blocked | Future / alternative |
|---|---|---|
| `devices` | Device mounts (e.g. `/dev/fuse`, `/dev/kvm`) are not mapped to Docker `HostConfig.devices` | Remove if optional (e.g. non-FUSE backups); future support requires capability gating |
| `privileged` | Privileged containers bypass sandbox isolation | Use targeted `cap_add` where possible |
| `pid`, `ipc`, `uts` | Host/shared namespace options are not exposed | — |
| `runtime`, `cgroup_parent`, `sysctls` | Custom runtimes, cgroups, and kernel sysctls are not mapped | — |
| `networks` (service-level) | LiteBin always creates a per-project bridge network (`litebin-<project_id>`) | Services reach each other by service name automatically |
| `network_mode` (other than `host`) | Only `host` (for background apps with `host-network`) is implemented | — |
| Direct `docker.sock` bind mount | Raw Docker socket access is blocked | Use a declared `docker.sock` mount and grant `docker-observe` |
| Service named `litebin-docker-proxy` | Reserved for LiteBin's managed Docker observation sidecar | Rename the service |

#### Overridden or ignored (non-blocking)

| Field | Behavior |
|---|---|
| `container_name` | Overridden to `litebin-<project>.<service>` |
| `env_file` | Loaded from the project directory on the node when containers start (all three spec forms; paths confined to `projects/<id>/`); `l8b ship` uploads referenced flat env files. Precedence matches docker: `environment:` > env_file > project runtime env — see [env-secrets.md](env-secrets.md) |
| `restart` | `no`, `always`, `unless-stopped`, and `on-failure[:N]` are applied as written; an unrecognized value blocks the deploy (docker parity). When unset, LiteBin defaults to `restart: no` so sleep stays sticky |
| `logging` | Overridden to `json-file` (`10m × 3`) |
| `deploy` | Swarm `deploy.*` is ignored; use top-level `memory` / `cpus` |
| `profiles` | Ignored; all services in the file are deployed |
| `security_opt` | Overridden with `no-new-privileges` |
| `dns` | Overridden by LiteBin's split-horizon resolver when enabled; otherwise ignored |
| `expose` | Ignored for routing; use `ports` (or LiteBin public service selection) for HTTP ingress |
| `platform` | Ignored; builds/pulls use the target node's architecture |
| `hostname`, `domainname`, `ulimits`, `init`, `stop_grace_period`, `stop_signal` | Ignored (LiteBin manages stop timeouts) |

---

## Per-Project Networks

Each multi-service project gets its own Docker bridge network:

```
litebin-{project_id}    (e.g., litebin-myapp)
```

### Who connects to the network

| Component | Why |
|---|---|
| **Caddy** | Routes external traffic directly to the public service container |
| **Orchestrator** | Auto-wake fallback (502/503/504 → orchestrator → wake → retry) |
| **Each service container** | DNS-based service discovery between services |

### DNS aliases

Each service container gets:
- **Hostname**: service name (e.g., `web`, `api`, `db`)
- **DNS alias** in the network: service name (e.g., `web` resolves to the container's network IP)

This means services can reach each other using just the service name:
```
web → http://api:8080/health
api → postgres://db:5432/mydb
```

### Network lifecycle

| Event | Action |
|---|---|
| Deploy / Start | `ensure_project_network` — creates if not exists (idempotent) |
| Orchestrator restart | `connect_to_project_networks` — scans all `litebin-*` networks, reconnects |
| Project delete | `remove_project_network` — tears down the network |

---

## Public Service

Every multi-service project has at most one **public service** — the service that receives external HTTP traffic. Detection priority:

1. Service with label `litebin.public=true`
2. Service exposing port 80 or 443 (if exactly one)
3. Service exposing any port (if exactly one)
4. None — internal-only projects allowed

Only the public service gets a host port binding. Non-public services are internal-only on the Docker network.

---

## Internal Service Routing

### Caddy route logic

All running projects route directly to their container:

| Project type | Caddy routes to |
|---|---|
| Single-service (running) | Direct to container upstream (`litebin-myapp:3000`) |
| Multi-service (running) | Direct to public service container (`litebin-myapp.web:3000`) |
| Any (stopped/crashed) | 502 → fallback to orchestrator for auto-wake |

### Why direct routing

Multi-service traffic goes straight from Caddy to the public service container. Routing it through the orchestrator would confine it to the orchestrator's proxy (reqwest), which speaks standard HTTP only; direct routing lets WebSocket, gRPC, SSE, and other protocols work natively.

Service health is handled by:

- **Docker restart policy** (`restart: unless-stopped`) — crashed containers auto-restart
- **Caddy 502 fallback** — if the public service container is down, Caddy falls back to the orchestrator which wakes all services
- **Dashboard** — manual start/stop/recreate of individual services

### Inter-service communication

Services within the same project communicate via the Docker network using service names:
```
web container → http://api:8080/api/data
api container → postgres://db:5432/appdb
```

No ports are exposed on the host for internal services. Caddy only knows about the public service.

---

## Service Dependency Levels

Services are started in order based on `depends_on` in compose.yaml.

### Topological sort

Uses BFS-based topological sort (Kahn's algorithm):

1. Compute in-degree for each service (count of dependencies)
2. Services with in-degree 0 form **level 0** (no dependencies)
3. Removing level 0 reduces in-degrees; services reaching in-degree 0 form **level 1**
4. Repeat until all services are assigned

Example:
```
Level 0:  db, redis          (no dependencies)
Level 1:  api                (depends on db, redis)
Level 2:  web                (depends on api)
```

### Parallel within level, sequential between levels

```
start level 0:  [db] ─────┐
                 [redis] ──┤  parallel (JoinSet)
                            ↓  wait for all to complete
start level 1:  [api] ─────┤
                            ↓
start level 2:  [web] ─────┘
```

### Dependency conditions

Compose `depends_on` supports conditions:

| Condition | Behavior |
|---|---|
| `service_started` (default) | Wait for container to start |
| `service_healthy` | Wait for Docker healthcheck to report healthy |
| `service_completed_successfully` | Wait for container to exit with code 0 |

When a downstream service depends on another with `service_healthy`, the orchestrator polls Docker inspect every 500ms for up to 60 seconds.

When a service is a dependency with `service_completed_successfully`, LiteBin treats it as a **one-shot job**:

1. It runs during deploy / cold start and LiteBin waits for exit code 0 before starting dependents
2. After success its status is `completed` (not `stopped`)
3. Completed jobs do **not** make the project `degraded` and are not restarted on partial wake recovery
4. If the one-shot container is removed (redeploy / force recreate), it runs again; a still-present exit-0 container is left alone (Compose behavior)

Detection: any service named as a `service_completed_successfully` dependency, **or** any service with the label `litebin.oneshot=true` (for fire-and-forget init tasks that nothing depends on, e.g. a seeder that runs after the app starts).

```yaml
services:
  seed:
    image: app
    labels:
      litebin.oneshot: "true"
    depends_on:
      app: { condition: service_started }
```

### Rollback on failure

When `rollback_on_failure` is true (deploy and dashboard recreate), if any service fails to start, all previously started containers in the project are stopped and removed.

---

## Health Checks

### Docker restart policy (recommended)

Services with `restart: unless-stopped` in their compose file will automatically restart if they crash. This is the primary health recovery mechanism for multi-service projects:

```yaml
services:
  api:
    image: myapp
    restart: unless-stopped
  db:
    image: postgres:16
    restart: unless-stopped
```

Without a restart policy, crashed containers stay down until manually restarted from the dashboard.

### Degraded state recovery

When non-public services are down but the public service is healthy, traffic continues to flow normally. Crashed services with `restart: unless-stopped` will recover automatically via Docker. For services without a restart policy, use the dashboard to restart them individually.

### Startup health checks

After each container starts during `start_services`:
1. **Network readiness**: Polls every 200ms for up to 10s until Docker assigns a valid IP
2. **Docker healthcheck** (if required by downstream): Polls every 500ms for up to 60s for `HEALTHY` status

---

## Database: `project_services` Table

```sql
CREATE TABLE project_services (
    project_id      TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    service_name    TEXT NOT NULL,
    image           TEXT NOT NULL,
    port            INTEGER,
    cmd             TEXT,
    is_public       INTEGER NOT NULL DEFAULT 0,
    depends_on      TEXT,                    -- JSON array: '["db","redis"]'
    container_id    TEXT,
    mapped_port     INTEGER,
    memory_limit_mb INTEGER,
    cpu_limit       REAL,
    status          TEXT NOT NULL DEFAULT 'stopped',  -- pending|unconfigured|deploying|running|stopped|error|completed
    instance_id     TEXT DEFAULT NULL,
    PRIMARY KEY (project_id, service_name)
);
```

Denormalized fields on `projects` for the fast health-check path (no JOINs needed):
- `service_count INTEGER DEFAULT 1` — number of services
- `service_summary TEXT` — e.g., `"db:api:web"`

---

## Compose Parsing

### Supported fields

| Field | Support |
|---|---|
| `image` / `build` | String or object form |
| `command` / `entrypoint` | String or list form |
| `environment` | Map or list form (compose env takes precedence over LiteBin env overrides). Note: unlike single-image deploys, compose services do **not** get a `PORT` env injected — the file itself is the port contract; set `PORT` in `environment`/`env_file` if the app reads it |
| `ports` | Short syntax strings (`"8080"`, `"80:3000"`, `"9090/udp"`), long syntax (`target:`/`published:`/`protocol:`/`host_ip:` — normalized to short form; `mode`/`app_protocol` ignored), and ranges (`"3000-3005"`, expanded). Container-only entries are never published on the host — services reach each other over the managed network. An explicit `HOST:CONTAINER` mapping publishes that host port (requires the `raw-ports` capability; reserved ports are refused) — the deploy prompt can rewrite such mappings to container-only for you. See the [capability reference](capabilities.md). See [FAQ: LiteBin-reserved ports](faq.md#litebin-reserved-ports-even-with-allow-raw-ports). |
| `depends_on` | List form or map form with conditions |
| `volumes` | Supported |
| `healthcheck` | List form and string form (`CMD`/`CMD-SHELL`), with `interval`, `timeout`, `retries`, `start_period` and `start_interval`. |
| `labels` | Applied to the container (map and `KEY=VALUE` list forms); `litebin.*` and `com.docker.compose.*` prefixes are reserved — `litebin.public=true` / `litebin.oneshot=true` steer LiteBin behavior |
| `memory` / `cpus` | Supported (`"512m"`, `"1g"`, `"1.5"`) |
| `cap_add` / `cap_drop` | Supported |
| `read_only` / `tmpfs` / `extra_hosts` | Supported |

Unknown or not-yet-mapped fields (e.g. `pull_policy`, `secrets`, `extends`, `links`) are captured by the parser (`#[serde(flatten)]`) and reported as `ignored` findings: the deploy proceeds **without** them, so files from the wild (and re-imported projects) still run — the structured report lists exactly what was dropped. The curated security/networking fields in the table above stay `unsupported` and block the deploy with a fix suggestion.

### Variable interpolation

Variable interpolation is supported: `${VAR}`, `${VAR:-default}`, `${VAR:+alternate}`, `$VAR`, and `$$` (escaped). Variables are resolved from the compose `environment` section, `.env` files, and system environment variables.

### Validation pipeline

Four checks run in order on deploy:

1. **Ghost dependencies** — all `depends_on` references must point to services in the same compose file
2. **Cycle detection** — Kahn's algorithm; if topological sort can't include all services, a cycle exists
3. **Topological sort** — produces flat start order (also validates DAG)
4. **Public service detection** — returns error if multiple services have `litebin.public=true`

---

## Unified `start_services()` Function

The orchestrator has a single `start_services()` function in `multi_service.rs` that handles all container startup scenarios:

```rust
pub async fn start_services(
    state: &AppState,
    project_id: &str,
    compose: &ComposeFile,
    opts: StartServicesOpts,
) -> Result<(), Response>

pub struct StartServicesOpts {
    pub force_recreate: bool,        // deploy/recreate → true, wake/dashboard start → false
    pub pull_images: bool,           // wake/dashboard start → true, deploy → false (pulled beforehand)
    pub force_pull: bool,            // registry pull even when the image exists locally
    pub services: Option<HashSet<String>>,  // selective start/recreate, None = all
    pub connect_orchestrator: bool,   // always true
    pub rollback_on_failure: bool,    // deploy and dashboard recreate → true, others → false
    pub skip_dns_wait: bool,          // waker only: skip the trailing DNS wait
}
```

### Behavior

```
For each service level (parallel within level):
    if force_recreate:
        stop + remove existing container
        create new container
    else:
        if container exists and running → skip
        if container exists and stopped → docker start
        if container doesn't exist (or was deleted) → create new
        if docker start fails (stale DB) → remove stale, create new
```

### Callers

| Caller | force_recreate | pull_images | services | rollback |
|---|:---:|:---:|---|:---:|
| Wake (auto-start) | false | true | None (stopped set for a partial start) | false |
| Dashboard start project | first start only | true | None | false |
| Dashboard start service | true | false | Some({svc}) | false |
| Dashboard restart service | true | false | Some({svc}) | false |
| Dashboard recreate | true | false | None | true |
| Deploy compose | true | false | None | true |

---

## Unified Project Lock

All container-modifying operations share a single lock per project:

```rust
pub project_locks: Arc<DashMap<String, Arc<Semaphore>>>
```

Operations that acquire the lock:

- Wake (auto-start)
- Deploy / Redeploy (held until the background work finishes)
- Recreate (full or selective)
- Start / Stop / Restart
- Janitor auto-sleep
- Multi-service health check recovery
- Export and demo snapshots (while the project is stopped for a consistent copy)
- Undo import

Deleting a project does not take it; see [Failure Model](../architecture/failure-model.md).

The waker uses `AppState::try_lock_project` (non-blocking) — if the lock is held by a wake, the request holds on that wake's guard; if held by another operation (e.g., a deploy), browsers get the loading page and API clients get `503 + Retry-After`.

---

## Container Lifecycle State Machine

```
                    ┌──────────────┐
                    │   CREATED    │
                    │  (running)   │
                    └──────┬───────┘
                           │
              ┌────────────┼────────────┐
              │            │            │
              ▼            ▼            ▼
        ┌──────────┐ ┌──────────┐ ┌──────────┐
        │  STOPPED │ │ DEGRADED │ │  ERROR   │
        │(user stop│ │(some svc │ │(wake     │
        │ janitor) │ │ crashed) │ │ failed)  │
        └────┬─────┘ └────┬─────┘ └────┬─────┘
             │            │            │
             ▼            ▼            ▼
        ┌──────────────────────────────────┐
        │        START_SERVICES            │
        │  force_recreate=false (wake)     │
        │  force_recreate=true  (deploy)   │
        └──────────────────────────────────┘
```

---

## Key Invariants

1. **`project_services.status` always reflects reality** — every flow that touches containers updates the DB.
2. **One function handles all start scenarios** — no duplication between waker, dashboard, and deploy.
3. **`docker start` is always tried first** (unless `force_recreate`). On failure, falls back to recreate.
4. **Network is always connected** before starting containers.
5. **DNS wait only when needed** — skipped when all containers were just started (not created).

---

## Further Reading

- [Architecture](../architecture/architecture.md) — full system overview, component responsibilities, database schema
- [Scale-to-Zero](../architecture/scale-to-zero.md) — wake-on-request and idle auto-stop flows, single and multi-service
- [Multi-Server Setup](multi-server.md) — adding agents, routing modes, certificate architecture
- [Design Decisions](../architecture/decisions.md) — why Rust, Caddy, SQLite, Docker (not K8s)
- [Failure Model](../architecture/failure-model.md) — how every component handles failures and recovery
- [User Flows](../architecture/user-flows.md) — all user-triggerable scenarios and their current status
