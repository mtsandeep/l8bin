# Frequently Asked Questions & Troubleshooting

## Table of Contents

- [mTLS Certificates](#mtls-certificates)
- [Agent Not Connecting](#agent-not-connecting)
- [Dashboard is Slow / Endpoints Timing Out](#dashboard-is-slow--endpoints-timing-out)
- [Docker Logs](#docker-logs)
- [Networking & Firewalls](#networking--firewalls)
- [IPv6-Only VPS](#ipv6-only-vps)
- [Environment Variables (.env)](#environment-variables-env)
- [Docker Compose / Multi-Service](#docker-compose--multi-service)
- [Docker Socket Access](#my-app-uses-docker-socket-varrundockersock-but-its-not-working)
- [Non-HTTP ports and auto-wake](#non-http-ports-and-auto-wake)
- [Build Context & .dockerignore](#build-context--dockerignore)
- [Volumes & Persistent Data](#volumes--persistent-data)
- [Custom Routes Not Working](#custom-routes-not-working)
- [Custom Domains & www](#custom-domains--www)
- [Docker Images & Disk Space](#docker-images--disk-space)
- [Memory Usage](#memory-usage)
- [Registries & Mirrors](#registries--mirrors)
- [Demo Mode & Project Naming](#demo-mode--project-naming)

For a comprehensive view of how LiteBin handles failures at every layer, see [Failure Model](../architecture/failure-model.md). For why these architectural choices were made, see [Design Decisions](../architecture/decisions.md).

---

## mTLS Certificates

### How to check if certs were created properly on the master

```bash
# Check host filesystem (run as root)
ls -la /etc/litebin/certs/
# Expected files: ca.pem, server.pem, server-key.pem, agent.pem, agent-key.pem

# Check inside the orchestrator container
docker exec litebin-orchestrator ls -la /certs/
```

### How to check if certs were deployed properly on the agent

```bash
# Check host filesystem
ls -la /etc/litebin/certs/
# Expected files: ca.pem, agent.pem, agent-key.pem

# Check inside the agent container
docker exec litebin-agent ls -la /certs/

# Test the agent health endpoint with mTLS
curl -v --cert /etc/litebin/certs/agent.pem \
  --key /etc/litebin/certs/agent-key.pem \
  --cacert /etc/litebin/certs/ca.pem \
  https://localhost:5083/health
# Expected: JSON response with version, memory_total, cpu_cores, etc.
```

### Cert files and their roles

| File | Used By | Purpose |
|------|---------|---------|
| `ca.pem` | Master + Agent | Root CA that signs both master and agent certs |
| `server.pem` | Master (orchestrator) | Master identity — used when the orchestrator connects to agents |
| `server-key.pem` | Master (orchestrator) | Private key for `server.pem` |
| `agent.pem` | Agent | Shared agent identity — TLS on the agent API (port 5083); same file on every agent |
| `agent-key.pem` | Agent | Private key for `agent.pem` |

### How to show the cert bundle for adding a new agent

```bash
# On the master
curl -fsSL https://l8b.in | bash -s certs --show-bundle
```

### How to regenerate all certs (invalidates all agents)

```bash
# On the master — all agents will need to re-run --update-certs after this
curl -fsSL https://l8b.in | bash -s certs --regenerate
```

### How to update certs on an existing agent

```bash
# On the agent — paste the bundle from `certs --show-bundle` when prompted
curl -fsSL https://l8b.in | bash -s agent --update-certs
```

---

## Agent Not Connecting

### Symptoms

- Agent stuck in `pending_setup` status in the dashboard
- Orchestrator logs show repeated `agent unreachable` warnings
- Node status never changes to `online`

### Step-by-step debug

**1. Is the agent process actually running?**

```bash
# On the agent server
docker ps --filter "name=litebin-agent" --format "table {{.Names}}\t{{.Status}}\t{{.Ports}}"
```

If status is not `Up`, check the logs (see [Docker Logs](#docker-logs) section).

**2. Is the agent listening on the expected port?**

```bash
# On the agent server
ss -tlnp | grep 5083
```

**3. Is the master reachable from the agent?**

```bash
# On the agent server — replace MASTER_IP with your master's public IP
nc -zv MASTER_IP 443 -w 5
```

**4. Is the agent reachable from the master?**

```bash
# On the master server — replace AGENT_IP with your agent's public IP
nc -zv AGENT_IP 5083 -w 5
```

If this times out, see [Networking & Firewalls](#networking--firewalls).

**5. Check orchestrator heartbeat logs**

```bash
docker logs litebin-orchestrator --tail 50 2>&1 | grep -i "heartbeat\|agent unreachable\|pending_setup"
```

---

## Dashboard is Slow / Endpoints Timing Out

### Symptoms

- `/nodes/image-stats` takes a long time to respond
- Node list or other pages load slowly

### Common cause

Endpoints that fan out to agents wait on every node the dashboard believes is online. `/nodes/image-stats` asks them all at once with a 5-second limit per node, so an agent that is unreachable but not yet marked offline costs about 5 seconds per call — until three failed heartbeats (30 s apart) take it offline.

### Debug

```bash
# Check orchestrator logs for failed agent calls
docker logs litebin-orchestrator --tail 100 2>&1 | grep -i "failed\|timeout\|unreachable"
```

### Fix

Ensure all registered agents are reachable. Remove or decommission unreachable nodes from the dashboard. See [Agent Not Connecting](#agent-not-connecting) to fix the unreachable agent.

> **Dashboard not loading at all?** The dashboard host is served through the orchestrator — Caddy sends it all traffic and the orchestrator streams non-API requests to the dashboard container. If the orchestrator is down, the dashboard is down; check `docker logs litebin-orchestrator` first.

---

## Docker Logs

### Container names

| Container | Service |
|-----------|---------|
| `litebin-orchestrator` | Master API server, heartbeat, janitor, project management |
| `litebin-dashboard` | Frontend web UI (Nginx) |
| `litebin-caddy` | Reverse proxy on the master (TLS termination, routing) |
| `litebin-agent` | Worker node daemon (runs on remote servers) |
| `litebin-agent-caddy` | Reverse proxy on the agent (app traffic) |

### Useful log commands

```bash
# Last 100 lines of orchestrator logs
docker logs litebin-orchestrator --tail 100

# Last 100 lines of agent logs
docker logs litebin-agent --tail 100

# Follow orchestrator logs live (Ctrl+C to stop)
docker logs litebin-orchestrator -f

# Filter for heartbeat/connection issues
docker logs litebin-orchestrator --tail 200 2>&1 | grep -i "heartbeat\|connect\|unreachable"

# Filter for agent errors
docker logs litebin-agent --tail 200 2>&1 | grep -i "error\|warn"

# Filter for Caddy routing issues
docker logs litebin-caddy --tail 100 2>&1 | grep -i "error\|502\|503"

# Filter for image-related issues
docker logs litebin-orchestrator --tail 100 2>&1 | grep -i "image"
```

### What orchestrator logs tell you

| Log message | Meaning |
|-------------|---------|
| `heartbeat: node online` | Agent health check succeeded, node is healthy |
| `heartbeat: node poll failed` | A health check did not succeed; the line carries the running `fail_count` |
| `heartbeat: node marked offline, triggering reconciliation` | 3 consecutive heartbeat failures, node is now offline |
| `heartbeat: attempting to connect pending_setup node` | Trying to push config to a new agent |
| `heartbeat: config pushed to agent` | Agent registration succeeded |
| `agent returned non-success for image stats` | An agent answered the image-stats health check with an error status; that node is left out |
| `node '<id>' not found in client pool` | The agent has no mTLS client yet — it was never registered, or the orchestrator restarted and the heartbeat hasn't reconnected it |

---

## Networking & Firewalls

### Required ports

| Port | Protocol | Where | Purpose |
|------|----------|-------|---------|
| 80 | TCP | Master + Agent | HTTP (redirects to HTTPS) |
| 443 | TCP + UDP | Master + Agent | HTTPS (app traffic, QUIC) |
| 5083 | TCP | Agent only | Orchestrator-to-agent mTLS API |

Port 443 on the agent is only needed if using `cloudflare_dns` routing mode. With `master_proxy` (default), only 5083 is needed externally.

### Checking UFW (OS-level firewall)

```bash
sudo ufw status
sudo ufw allow 5083/tcp
```

### Cloud provider firewalls

UFW only controls the OS-level firewall. Most cloud providers (DigitalOcean, Vultr, AWS, GCP, Hetzner) have **separate cloud firewalls** that block traffic before it reaches the VM. You must open port 5083 in both places:

- **DigitalOcean:** Networking → Firewalls → Inbound Rules → Add Custom TCP 5083
- **Vultr:** Settings → Firewall → Edit Firewall Group → Inbound Rules → Add TCP 5083
- **Hetzner:** Firewalls → Add rule → TCP 5083
- **AWS:** Security Groups → Inbound Rules → Custom TCP 5083

### Quick connectivity test

```bash
# From master to agent (replace AGENT_IP)
nc -zv AGENT_IP 5083 -w 5
# Success: "Connection to AGENT_IP 5083 port [tcp/*] succeeded!"
# Failure: "timed out" or "Connection refused"
```

---

## IPv6-Only VPS

LiteBin runs on IPv6-only VPSes (Vultr's $2.50 tier, Hetzner v6-only, free tiers). The host needs five one-time preparation steps; everything inside LiteBin (proxying, wakes, TLS) is IPv6-ready.

### 1. Outbound to IPv4-only services (GitHub, Docker Hub) — DNS64

GitHub and Docker Hub have no IPv6 addresses, so an IPv6-only box can't reach them until DNS is pointed at DNS64 resolvers (they synthesize reachable IPv6 addresses for IPv4-only names):

```bash
cp /etc/resolv.conf /etc/resolv.conf.bak
printf 'nameserver 2a00:1098:2c::1\nnameserver 2a01:4f9:c010:3f02::1\nnameserver 2a00:1098:2b::1\n' > /etc/resolv.conf
chattr +i /etc/resolv.conf   # cloud-init would otherwise overwrite it on reboot
```

Public resolvers above are from [nat64.net](https://nat64.net); prefer your provider's NAT64 if it offers one. Verify: `curl -sS https://api.github.com/zen` should print a quote.

### 2. Docker daemon — IPv6 for image builds

```bash
echo '{"ipv6": true, "fixed-cidr-v6": "fd00:beef:cafe::/64"}' > /etc/docker/daemon.json
systemctl restart docker
```

### 3. Compose network — IPv6 for runtime containers

```bash
sed -i 's/^    name: litebin-network$/    name: litebin-network\n    enable_ipv6: true/' /opt/litebin/docker-compose.yml
cd /opt/litebin && docker compose up -d --force-recreate
```

(`--force-recreate` matters: after a network change, a plain `up -d` can leave stale endpoints that no longer carry the service aliases — names like `dashboard` stop resolving with 502s.)

**Note:** the installer regenerates `docker-compose.yml` on updates — re-run this step after each LiteBin update.

### 4. Domain — enter it manually at install

The installer's tryout domain auto-detection reads an IPv4 address (on IPv6-only hosts behind NAT64 it picks the gateway's IP). Skip the tryout (answer "Yes" at the prompt; unattended, avoid `--auto-domain`) and pass either a real domain or the dashed-IPv6 sslip form of your address with `--domain`:

```bash
IP6=$(curl -6 -s https://api64.ipify.org)
echo "${IP6//:/-}.sslip.io"   # e.g. 2001-19f0-...-4369.sslip.io
```

The dashboard then lives at `https://l8bin.<that-host>` (or whichever dashboard subdomain you chose).

### 5. Real domains — Cloudflare AAAA + proxy

Create `AAAA` records pointing at your IPv6 address with the **orange cloud (proxied) on**, and use `master_proxy` routing. Proxied is what makes the site reachable from IPv4-only visitors — an IPv6-only server has no other way to serve them. Set Cloudflare SSL/TLS mode to Full (strict).

### Known limits on IPv6-only boxes

| Limit | Workaround |
|---|---|
| No IPv4 visitors without a fronting proxy | Keep Cloudflare proxied on (or any CDN / your own dual-stack relay) |
| Outbound IPv4 depends on a NAT64 gateway | Provider NAT64, or self-host (Jool/Tayga) on a dual-stack box |
| Apps dialing hard-coded IPv4 literals fail | DNS64 only fixes name-based dials; run `clatd` (464XLAT) on the host |

---

## Environment Variables (.env)

### Where do I put runtime environment variables?

Runtime env vars live in `projects/<project_id>/.env` on the machine that runs your container. There are two ways to edit them — both write the same file:

**Option 1 — remotely via the CLI / env API (no SSH):**

```bash
l8b env push myapp --file .env.production            # merge into existing
l8b env push myapp --file .env.production --apply    # + recreate now
l8b env list myapp                                    # keys with masked previews only
```

Values are write-only through the API (never readable back); changes apply on the next container start.

**Option 2 — edit the file directly on the node:**

```bash
# on the machine running the container:
echo "DATABASE_URL=postgres://user:pass@db:5432/mydb" >> litebin/projects/myapp/.env
```

LiteBin auto-detects file changes and recreates the container with the new values on the next start. See [env-secrets.md](env-secrets.md) for the full guide.

### My app doesn't see the env vars I set

1. If you pushed via `l8b env push` without `--apply`, the changes apply on the next container start — run `l8b restart myapp` or push with `--apply`.
2. If you edited the file directly, make sure it's on the correct machine (the one running the container) at `litebin/projects/<project_id>/.env`.
3. `l8b env list myapp` prints a *Pending* line while changes are not yet applied (the API field is `pending_apply`).
4. Build-time env vars (from `l8b ship --secret .env`) are supplied to the build only and are separate from runtime vars — see [env-secrets.md](env-secrets.md).

### Can I use `${VAR}` in my docker-compose.yml?

Yes. LiteBin supports Docker Compose variable interpolation: `${VAR}`, `${VAR:-default}`, `${VAR:+alternate}`, `$VAR`, and `$$` (escaped literal). Variables are resolved from the compose `environment` section first, then `.env` files, then system environment.

```yaml
services:
  api:
    image: myapp-api
    environment:
      - DATABASE_URL=${DATABASE_URL:-postgres://localhost:5432/mydb}
      - PORT=${APP_PORT:-3000}
```

---

## Docker Compose / Multi-Service

### How do I deploy a multi-service app?

If a `compose.yaml`, `compose.yml`, `docker-compose.yaml`, or `docker-compose.yml` exists in your project, LiteBin auto-detects it and deploys as multi-service:

```bash
# Interactive (guided)
l8b ship

# Non-interactive (CI/CD)
l8b deploy --project myapp

# Rebuild only specific services
l8b deploy --project myapp --service api --service worker
```

### Can I view my compose file from the dashboard?

Yes. Open the project's **App** settings popover and click **View** next to **Docker Compose**. The modal shows the master's stored `compose.yaml` — the file LiteBin actually uses to start the project — with comments and formatting preserved, plus the host-side path so you can edit it over SSH. Values under `environment`, `build.args`, and sensitive `labels` are replaced with `**redacted**`; `${VAR}` references stay visible, and `.env` values are never shown (use **Environment** for those keys).

The view is read-only and is not a diff against your original upload: redeploys replace the stored file, and *Remove host ports* rewrites it to container-only mappings before saving.

### I edited compose.yaml on the node — why didn't it apply?

The master's copy is authoritative. On a remote node, every start/recreate sends the master's `compose.yaml` and overwrites the node's copy, so edits made only on the node are lost. Change the file in your repo (or through the deploy flow) and redeploy. See [Multi-Server → Where Project Files Live](multi-server.md#where-project-files-live-master-vs-node).

### Why is my deploy asking for raw-ports (host ports)?

Compose files shared by projects are written for local `docker compose up`, where `ports: - "8080:8080"` is how you reach the app on localhost. On LiteBin that mapping means "publish host port 8080 on the node" — which needs the **raw-ports** capability and a free port on the host. In most stacks nothing outside the project needs it: services reach each other over the managed Docker network by service name, and the public service gets a managed URL automatically.

**You usually don't need host ports at all.** Your options, in order of preference:

1. **Remove them** — delete the `ports:` entry or shorten it to container-only syntax (`"8080:8080"` → `"8080"`). Nothing else changes: the service still listens on 8080, other services still reach it, healthchecks still work.
2. **Let LiteBin remove them** — the deploy prompt and dashboard offer *Remove host ports*: the stored compose is rewritten to container-only for you, so the project no longer requires raw-ports. Equivalent to option 1, done by the platform (CI: `--strip-host-ports`).
3. **Grant raw-ports** — only when something *outside* the stack must reach a port on the node: non-HTTP protocols like a MySQL server for external clients (`"3306:3306"`) or game servers (`"25565:25565/udp"`). LiteBin binds exactly the host port you declared; see [LiteBin-reserved ports](#litebin-reserved-ports-even-with-allow-raw-ports).
4. **Defer** — deploy without deciding: the project and images are stored on the server, and starting stays blocked until you grant the capability in Settings → Capabilities (CI: `--defer-capability`).

To reach another *HTTP* service externally, prefer a route over a host port — see [Only one port is accessible for my service](#only-one-port-is-accessible-for-my-service). Full capability semantics are in the [capability reference](capabilities.md).

### Only one port is accessible for my service

LiteBin routes traffic to one port per project (the public service's port). Other ports are exposed on the container and accessible for inter-service communication via the Docker network — container-only `ports:` entries (`"3000"`) are never published on the host. To expose another port externally, either create a route for that internal port, or declare an explicit `HOST:CONTAINER` mapping (`"25565:25565/udp"`) and grant the **raw-ports** capability — LiteBin then binds exactly that host port, including non-HTTP protocols like UDP. See [Non-HTTP ports and auto-wake](#non-http-ports-and-auto-wake) for caveats.

The public service is detected automatically — no labels or config needed:

1. If a service has `litebin.public=true`, it wins (error if multiple have it)
2. Otherwise, a service exposing container port 80 or 443 is picked (if exactly one)
3. Otherwise, if only one service exposes any port, that one is picked
4. Otherwise, the project has no public service (internal-only — useful for databases, workers, etc.)

### How do I run one-time jobs (migrations, seeding, admin setup)?

Add them as services. When something waits on the job with `depends_on: { condition: service_completed_successfully }`, LiteBin treats it as a one-shot — it runs to exit 0 before dependents start, no label needed:

```yaml
services:
  migrate:
    image: app
    command: ["migrate"]
  api:
    image: app
    depends_on:
      migrate: { condition: service_completed_successfully }
```

For a fire-and-forget task that nothing waits on — e.g. a seeder that runs *after* the app is healthy — add the `litebin.oneshot` label so LiteBin knows the exit is expected:

```yaml
services:
  seed:
    image: app
    labels:
      litebin.oneshot: "true"
    depends_on:
      api: { condition: service_healthy }
```

One-shot jobs show `completed` instead of `stopped` and run again only when their container is removed (redeploy / force recreate) — a still-present exit-0 container is left alone. Full semantics: [multi-service → dependency conditions](multi-service.md#dependency-conditions).

### LiteBin-reserved ports (even with Allow raw ports)

With **Allow raw ports** enabled, an explicit `HOST:CONTAINER` mapping binds the host port you chose (e.g., `ports: - "25565:25565/udp"` for a Minecraft server; `"8080:25565/udp"` would bind host 8080). If that host port is already in use on the node, the deploy fails with a clear message — change the mapping or expose the service via a route instead.

The following ports are reserved for LiteBin's own services and are **never bound on the host**, even with `Allow raw ports` enabled:

| Port | Used by | Source |
|---|---|---|
| 80 | Caddy HTTP | Fixed (Caddyfile) |
| 443 | Caddy HTTPS / HTTP/3 | Fixed (Caddyfile) |
| 2019 | Caddy admin API | Fixed (Caddyfile) |
| 5080 | Orchestrator HTTP | `PORT` env var, default 5080 |
| 5083 | Agent host port | Conventional install-script mapping |
| 8443 | Agent internal HTTPS | `AGENT_PORT` env var, default 8443 |
| 53 | Split-DNS sidecar (when same-host reachability is enabled) | Fixed |

The reservation applies to the **host** side of a mapping. If your compose declares a reserved host port (e.g., `ports: - "443:8080/tcp"`), that binding is silently skipped with a warning log — everything else about the deploy is unaffected. This includes the public service: its Caddy route (the project subdomain) always works, and an explicit `HOST:CONTAINER` mapping publishes the chosen host port directly, alongside the route. Apps that need raw external access (game servers, non-HTTP databases) should simply pick a host port outside the reserved list.

### Networks defined in my compose file are ignored

LiteBin creates and manages a single Docker network per project (`litebin-{project_id}`) and connects bridged services to it. Custom Compose networks are not created. Background services may instead request `network_mode: host` with the `host-network` capability; this requires a Linux Docker engine in rootful mode and cannot be combined with Compose `ports` or custom networks.

Docker Desktop requires version 4.34 or newer with **Settings → Resources → Network → Enable host networking** turned on. Apply the setting and restart Docker Desktop before deploying the project. Only Linux containers are supported, and Enhanced Container Isolation must be disabled.

### My app uses Docker socket (`/var/run/docker.sock`) but it's not working

LiteBin always strips raw Docker socket mounts, including mounts marked read-only. If your app only needs to observe containers:

1. Open the project settings in the dashboard
2. Grant **Docker observation**

LiteBin creates a managed HAProxy sidecar with an endpoint-allowlisted, read-only policy and injects `DOCKER_HOST` only into services that declared the socket. Observation is host-wide: responses may include metadata, environment values, and logs from other projects on that node.

Without `docker-observe`, the raw socket is removed and no replacement is provided. Mutating Docker access is not supported.

For an approved host-network service, the HAProxy sidecar stays bridged and LiteBin injects a Docker-assigned loopback endpoint such as `tcp://127.0.0.1:49152`. The proxy is not exposed on external host interfaces.

### Non-HTTP ports and auto-wake

Auto-wake (sleep on idle, start on request) only works for **HTTP traffic** routed through Caddy. Ports bound directly on the host (via "Allow raw ports") bypass Caddy entirely, so incoming TCP/UDP traffic cannot wake a stopped container. Idle detection only sees Caddy traffic, so a project with raw ports still goes to sleep after the idle timeout even while those ports are busy — turn **Auto-stop** off for the project if they must stay reachable.

### My compose build context isn't found

Make sure your `build:` directive uses the correct path relative to the compose file. Both forms are supported:

```yaml
# String form
api:
  build: ./api

# Object form (with custom Dockerfile)
api:
  build:
    context: ./api
    dockerfile: Dockerfile.dev
```

---

## Build Context & .dockerignore

### How does `l8b` decide what to exclude from the Docker build context?

The CLI generates a `<Dockerfile>.dockerignore` next to your Dockerfile (Docker auto-detects it via the naming convention). The base content is taken from the **first** of these files that exists **in the project directory** (the folder passed to `--path`, or the current dir):

1. `.dockerignore`
2. `.gitignore` (fallback)

If `.dockerignore` is present, `.gitignore` is **ignored entirely** — they are not merged. This means a stray pattern in `.gitignore` (like a generated folder you need at build time) won't leak into the Docker context once you add a `.dockerignore`.

### My `COPY` fails with "excluded by .dockerignore" for a file that's only in `.gitignore`

This happens when there's no `.dockerignore` in the project dir, so the CLI falls back to `.gitignore` and copies its rules into the generated ignore file. Fix it by adding a `.dockerignore` that lists only what should actually be excluded from the Docker build.

Example — a project where generated docs live in `public/docs/` (gitignored), but the Dockerfile needs them:

```gitignore
# .gitignore
public/docs/
```

```dockerignore
# .dockerignore (now used instead of .gitignore)
node_modules
dist
.git
*.log
```

With `.dockerignore` in place, `public/docs/` is no longer excluded from the Docker context and `COPY public/docs/ public/docs/` works.

### The CLI creates a `<Dockerfile>.dockerignore` — what about my own?

The CLI writes a `<Dockerfile>.dockerignore` (marked with a `# generated by l8b` first line, removed after the build) whose content is the chosen base (`.dockerignore` if present, else `.gitignore`) plus `!<file>` negations for exactly the env files you included in the build. The original `.dockerignore` is left untouched, and your local `.env` files are **never modified, renamed, or deleted**.

If you already have your own `<Dockerfile>.dockerignore`, the CLI leaves it completely alone and does not generate one — make sure it includes whatever env files your build needs. `l8b cleanup` only ever removes generated ignore files carrying the marker line.

---

## Volumes & Persistent Data

### "Permission denied" when my app writes to a volume

Some Docker images run as non-root users (e.g., `USER 1000:1000` or `USER appuser`). When LiteBin creates bind mount directories (`./data`) on the host, Docker creates them as root. The container process then can't write to them.

**How LiteBin handles this:**

LiteBin automatically fixes permissions before starting the container:

1. Inspects the image's `USER` directive via the Docker API
2. For numeric UIDs (`1000:1000`) — runs `chown` on the bind mount directory
3. For string usernames (`appuser`) — falls back to `chmod a+rw` (since the username may not exist on the host)
4. Skips entirely for root users and images with no `USER` directive

This works for both single-service and compose deployments, on **Linux hosts**.

**Windows Docker Desktop limitation:**

Bind mounts on Windows Docker Desktop go through a virtiofs/9p filesystem layer that ignores Linux `chown`/`chmod` calls. If you see "Permission denied" on Windows, add `user: "0:0"` to your compose file:

```yaml
services:
  myapp:
    image: example/app:latest
    user: "0:0"
    volumes:
      - ./data:/app/data
```

**Recommended for production:**

On Linux hosts, the automatic fix works for most images. If your image uses a string username and you want precise ownership instead of the `chmod` fallback, set the numeric `user` in your compose:

```yaml
services:
  myapp:
    image: example/app:latest
    user: "1000:1000"
    volumes:
      - ./data:/app/data
```

### My data disappears when I redeploy

By default, container data is ephemeral. To persist data across recreations and redeployments, add volumes to your compose file:

```yaml
services:
  db:
    image: postgres:16
    volumes:
      - pgdata:/var/lib/postgresql/data

volumes:
  pgdata:
```

LiteBin scopes named volumes to `litebin_<project_id>_<name>`. Bind mounts using relative paths (`./data`) are stored under `projects/<project_id>/data/`. See [volumes.md](volumes.md) for details.

### How do I delete project volumes?

Volumes can be deleted from the dashboard or via the API:

```bash
# Delete a specific volume
curl -X DELETE https://l8bin.example.com/projects/myapp/volumes/pgdata \
  -H "Authorization: Bearer <token>"

# Delete all volumes for a project
curl -X DELETE https://l8bin.example.com/projects/myapp/volumes \
  -H "Authorization: Bearer <token>"
```

---

### What are anonymous volumes, and why does LiteBin call them ephemeral?

A compose mount with no name (`- /var/lib/postgresql/data` — target path only)
creates an **anonymous volume**: Docker gives it a random hash name and nothing
links it back to your compose file. Images can declare them too (the official
postgres image does).

They are ephemeral in practice: anything that recreates the container — a
redeploy, `docker compose down && up` — gives the new container a fresh empty
volume.

- The dashboard shows their size separately (`ephemeral` in the disk tooltip)
  and warns on duplicate/migrate/export when a project has them.
- **If the data matters, name it** — that's the standard fix:

```yaml
services:
  postgres:
    volumes:
      - pgdata:/var/lib/postgresql/data
volumes:
  pgdata:
```

Named volumes are carried by duplicate/migrate/export bundles and counted as
project data.

---

## Custom Routes Not Working

### My custom route returns 404

1. Ensure the project is running — custom routes are only active for running projects.
2. For path routes: the path is matched on the project's host (subdomain). E.g., `/api` on `myapp.example.com` matches `https://myapp.example.com/api`.
3. For alias routes: the alias must not conflict with other project IDs or existing aliases.
4. After creating a route, Caddy resyncs automatically within ~500ms.

### How do I route to a specific service port?

Set the upstream to the container name and port. For a multi-service project `myapp` with a backend service on port 9090:

```bash
curl -X POST https://l8bin.example.com/projects/myapp/routes \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{"route_type": "path", "path": "/api", "upstream": "litebin-myapp.backend:9090"}'
```

---

## Custom Domains & www

### Which host becomes canonical?

The domain you enter is the canonical one; the other variant gets a 301 redirect to it, path and query preserved:

| You enter | Canonical | Redirects |
|---|---|---|
| `domain.com` | `domain.com` | `www.domain.com` → `domain.com` |
| `www.domain.com` | `www.domain.com` | `domain.com` → `www.domain.com` |

Set it with `l8b domain set domain.com --project myapp` or in the dashboard's project settings. A sleeping project wakes on either variant; the redirect applies once it's running.

### DNS entries

The redirect happens at your server, so **both hostnames must resolve to it** — a missing record on the non-canonical variant means no redirect, just a failed lookup:

| Hostname | Record |
|---|---|
| `domain.com` (apex) | A → your server's public IP |
| `www.domain.com` | CNAME → `domain.com` (or its own A → server IP) |

These two records cover both rows of the table above, whichever one you entered. Notes:

- In `cloudflare_dns` routing mode, LiteBin creates A records for both variants automatically when the custom domain's zone is managed by the configured Cloudflare token; otherwise create them yourself as above.
- On Cloudflare you can use a flattened CNAME at the apex (`domain.com → myapp.example-server.com`) instead of the A record; at other providers the apex needs the A record.
- TLS certificates are issued on demand for both hostnames — nothing extra to set up. Proxied (orange-cloud) records in front of the server work fine.

### www isn't redirecting

Almost always DNS: check that the non-canonical hostname resolves (`dig www.domain.com +short`) before debugging redirects — the redirect only fires once the request reaches the server. If it resolves but redirects to a URL ending in `}`, update the orchestrator (fixed redirect template).

---

## Docker Images & Disk Space

### Does LiteBin clean up old Docker images?

Yes. LiteBin automatically removes old images in two scenarios:

- **On redeploy** — the previous image is removed by its sha256 digest after the new container starts successfully. This includes same-tag updates (e.g. redeploying `nginx:latest` when a new version is available). If the image is still used by another project, it is skipped.
- **On project deletion** — all images used by the project's services are removed, not just the public service. Images shared with other running projects are skipped.

### What about images that can't be removed?

If an image is still in use by another container (e.g. two projects share `postgres:16`), it is left in place. LiteBin only removes images that are no longer referenced by any container.

### What are dangling images?

Dangling images are untagged images left behind by Docker when a tag is reassigned to a newer version. LiteBin's digest-based cleanup prevents this from happening during normal operations. You can also manually prune any remaining dangling images from the dashboard (Nodes → Prune Images).

### Why does image backup ask for more free disk space than my compressed images?

Image backup preflight reads `docker inspect`'s `.Size`, which is always the **uncompressed** size. On classic `overlay2` (Docker 28 and earlier), exported layers are uncompressed (~`1.0×` of `.Size`). On Docker 29+ with the containerd image store (`io.containerd.snapshotter.v1`), compressed layers often export at `0.3×–0.5×` of `.Size`, but uncompressed or incompressible layers can still be `~1.0×`.

LiteBin streams `docker export` directly into `.l8b-image-cache/<project>/blobs/sha256/` (no temporary `save_tar` copy) and checks `max(0, sum(pending) - reclaimable_project_cache) + 256 MiB`, guarded by a 256 MiB live free-space floor during streaming. To see an image's actual exported size without writing to disk, run `docker save <image_id> | wc -c`. See [Project Backup — Image backup disk space and preflight](project-backup.md#image-backup-disk-space-and-preflight) for the full breakdown and the planned `skip_space_preflight` option.

### My disk is full of Docker images

LiteBin cleans up automatically on redeploy and delete. If you still need to reclaim space:

```bash
# Prune all dangling images on the host
docker image prune

# Prune ALL unused images (not just dangling)
docker image prune -a
```

---

## Memory Usage

### How much RAM does LiteBin itself use?

The platform (orchestrator + dashboard + Caddy proxy) idles at ~58MB — the landing page's memory card is live telemetry from the 512MB VPS that serves it, so you can check the current reading there. A 512MB VPS runs the platform plus several sleeping apps comfortably.

### Why does my server show more than 58MB?

Usually one of two reasons — both by design, not leaks:

**Caddy floats to ~60MB, more under heavy traffic.** On hosts with 2GB+ RAM the proxy runs with Go's default heap policy: it sizes its heap to roughly twice the live data — usage tracks traffic, plateaus when traffic does, and settles back slowly after a burst. On hosts under 2GB RAM LiteBin caps it automatically (`GOMEMLIMIT=35MiB`).

**The orchestrator reads 50–75MB and stays there — THP.** Check your host's Transparent Huge Pages policy (Debian and Ubuntu default to `always`):

```bash
cat /sys/kernel/mm/transparent_hugepage/enabled    # [always] madvise never
grep AnonHugePages /proc/$(pgrep -x litebin-orchest)/smaps_rollup   # nonzero = THP-backed heap
```

With THP on `always`, the kernel hands out memory in big 2MB chunks instead of small pages, and a partially-used chunk counts as fully used. Deploy spikes leave the orchestrator holding rounded-up chunks it can't hand back, so on such hosts it reads ~50–75MB even though only ~20MB is live data. With `madvise` or `never`, the same binary sits at ~20MB. A restart resets it.

Nothing is leaking and nothing is lost: under real memory pressure the kernel reclaims those pages, so the orchestrator yields RAM to your apps. On a roomy box, leave THP as the distro ships it — big-heap Node and Python apps (think Ghost, Uptime Kuma) and in-memory caches actually run faster with it: bigger pages mean the CPU's small address-translation cache (the TLB) covers far more memory per entry, a real speedup for memory-churning workloads. On a host where every 30MB matters, you can opt out until the next reboot:

```bash
echo madvise > /sys/kernel/mm/transparent_hugepage/enabled
```

On very small boxes also note: if the host has swap, the kernel parks cold pages in swap opportunistically, so per-process RSS understates real usage — check RSS+swap together, or just `docker stats`.

Measured numbers per host size, plus how to reproduce them: [memory-footprint.md](../dev/memory-footprint.md).

### Can I tune it?

Yes — both knobs are environment variables in the `.env` your compose loads (`docker compose up -d` to apply):

- **Caddy: `GOMEMLIMIT`** — a soft heap cap for the Go runtime, e.g. `GOMEMLIMIT=48MiB`. LiteBin already sets `35MiB` on hosts under 2GB RAM; on bigger hosts, setting it yourself trades a little CPU for bounded RAM.
- **Orchestrator and agent: `_RJEM_MALLOC_CONF`** — ships as `dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2` so freed memory returns to the OS promptly. The underscore prefix is required — the bundled jemalloc ignores plain `MALLOC_CONF`.

Deploys briefly spike ~20MB and settle back within seconds; a platform restart always returns the stack to its idle footprint.


## Registries & Mirrors

### Why are mirrors tried before the registry itself?

A mirror is a pull-through cache serving the exact same digests as the registry, so pulling from one is equivalent — and it keeps traffic (and Docker Hub rate limits) off the origin. Mirrors are tried in your chosen order and the registry itself is always the final fallback, so a dead mirror never breaks a deploy. This mirrors-first ordering is what Docker Engine and podman use as well. Mutable tags can lag on a mirror's cache; digest references (`@sha256:…`) are immune. See [Registries](registries.md).

### What does the default registry do?

Image names without a registry host — `nginx:alpine`, `myorg/app` — resolve through the starred default registry (Docker Hub out of the box), including its mirror chain. Bare names like `nginx` mean Docker Hub's `library/*` official images, which exist only on Docker Hub, so flagging a different registry as default only works if it mirrors Docker Hub's image paths. Fully-qualified names (`ghcr.io/owner/app`) always go to their own registry and ignore the default. See [Registries](registries.md).


## Demo Mode & Project Naming

### Are any project names reserved?

Demo instances are sibling projects named after their parent with a `l8b` marker, and those ids are generated:

- `{parent}-l8b-shared` — the shared instance (shared mode)
- `{parent}-l8b-edit-ab12` — the edit instance, with a random suffix
- `{parent}-l8b-demo`, `{parent}-l8b-demo-2`, … — session-mode pool instances

Treat those shapes as reserved. Nothing hard-fails: when the exact id is taken, LiteBin quietly creates the instance (or your project) under a `-2` suffix, so nothing breaks — but a name ending in `-l8b-shared`, `-l8b-edit` or `-l8b-demo` invites the confusion, so don't put the `l8b` marker in your own project names. Visitors are unaffected either way: the demo URL is always the parent's own host, and instance hosts are reachable only to those who know the name (session-pool direct hits bounce back to the demo host). See [Demo mode](demo-mode.md).
