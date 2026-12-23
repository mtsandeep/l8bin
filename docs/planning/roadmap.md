# Roadmap

Planned features beyond the current release. Ordered by priority and dependency. Plans either ship — their docs graduate into `docs/` — or get deleted; nothing is archived.

---

## What We Have Today

### Deployment
- Single-service Docker container deployment
- Multi-service docker-compose deployment (variant stacks; `--build` / `--pull`)
- GitHub Action (`mtsandeep/l8bin-action@v1`) for CI/CD auto-deploy, with architecture-matched runners
- CLI tool `l8b` for terminal and CI workflows ([cli-reference.md](../reference/cli-reference.md))
- Custom Docker images, including `sha256:` uploaded images with layer-deduplicated incremental deploys ([image-layers.md](../topics/image-layers.md))
- Managed registries — credentials, mirrors, a default pull registry, and a push target ([registries.md](../topics/registries.md))
- Per-project environment variables; runtime env editing from the dashboard, `PUT /projects/{id}/env`, and `l8b env push` — values write-only ([env-secrets.md](../topics/env-secrets.md))
- Named volumes and bind mounts, with real per-project disk usage ([volumes.md](../topics/volumes.md))
- Resource limits (CPU / memory) per project and per compose service, with defaults
- Multiple deploy destinations (`l8b dest`) and `l8b.toml` project defaults
- Lifecycle: start, stop, restart (recreate — applies pending env changes), redeploy with pull-latest; restart policy follows compose
- Read-only compose viewer in the dashboard
- Export / import bundles (flat `.l8b.tar.gz`, optional age encryption) and project duplication ([multi-server.md](../topics/multi-server.md))
- Demo mode — public demos with scheduled resets or per-session instances ([demo-mode.md](../topics/demo-mode.md))
- GitHub App / PAT connect with repo browsing and deploy-from-repo ([github-connect.md](../topics/github-connect.md))
- Self-update — `l8b update`, the dashboard updater, staged master updates, agent updates with logs
- Installers: `install.sh` (master / agent / CLI; headless, version-pinned, beta channel, first-run setup code) and `install-windows.ps1`; published multi-arch Docker images and a manual Compose bundle

### Networking
- Automatic TLS via Caddy (on-demand Let's Encrypt)
- Custom domains and custom routes (path + alias subdomain) per project
- Routing modes: master proxy, Cloudflare DNS (zone-aware sync that never overwrites unknown records), or manual DNS
- Platform domain change with a staged switch and 24-hour grace window; temporary sslip.io mode ([domains.md](../topics/domains.md))
- Same-host reachability — host aliases (always on) and a split-horizon DNS sidecar (opt-in) ([domains.md](../topics/domains.md), [same-host-reachability.md](../architecture/same-host-reachability.md))
- Auto-wake on request (held wake requests, one waker protocol for both routing modes); auto-sleep after inactivity
- IPv6-ready networking — dual-stack binds and address-family fallback; IPv6-only hosts with documented preparation ([faq.md](../topics/faq.md))
- Edge compression on proxy routes

### Multi-Node
- Orchestrator + agent architecture with mTLS
- Add, edit, and remove agent nodes from the dashboard
- Deploy projects to any node
- Agent health monitoring with backoff and reconciliation; agents keep serving when the master is down
- Project migration between nodes ([multi-server.md](../topics/multi-server.md))
- Agent updates from the dashboard or `l8b update --agent`

### Management
- Web dashboard
- API tokens with cumulative scopes (read → deploy → manage → admin), project binding, and custom labels ([ai-native.md](../topics/ai-native.md))
- Resource limits (CPU / memory) per project
- HAProxy-based read-only Docker observation for approved services
- Project capabilities (Docker observation, permission-gated host networking, and raw ports) ([capabilities.md](../topics/capabilities.md))
- Janitor (auto-stop idle projects)
- Crash recovery via auto-wake
- Adopt foreign containers as projects (scan + import) ([import-containers.md](../topics/import-containers.md))
- Platform SQLite backup via Litestream — opt-in, S3/R2 destination, named restore points, manual backups, restore undo ([backup.md](../topics/backup.md))
- Project backup hooks — a Rustic runner on every node and backup-scoped tokens for an external tool ([project-backup.md](../topics/project-backup.md))
- Resource protection that keeps the Docker daemon and sshd alive under app pressure ([resource-protection.md](../architecture/resource-protection.md))

### Agents & AI
- `l8b` as an agent-facing CLI (`init`, `doctor`, `setup`, `domain`, `env`, device-flow `login`)
- Stdio MCP server exposing l8b as tools ([ai-native.md](../topics/ai-native.md))
- Drop-in `AGENTS.md` template (`l8b init --agents`)

### Observability
- Metrics (CPU / memory / disk per project)
- Log viewing per service (10 MB stored) and deploy logs
- Memory footprint tuning (jemalloc; the whole platform idles at ~58 MB — [faq.md](../topics/faq.md#memory-usage), [memory-footprint.md](../dev/memory-footprint.md))

---

## Phase 1: Complete Backup & Recovery

Backups exist; getting the data back does not. Full plans: [disaster-recovery.md](disaster-recovery.md).

### What
1. **Restore into an existing project** — replace a project's files, named volumes, and uploaded images from a bundle of the same project. Backend shipped — dashboard local restore available; external-tool integration pending. See [restore-existing.md](restore-existing.md).
2. **Master disaster recovery** — `install.sh master --restore`: S3/R2 prompts, Litestream restore, DB patching, then a normal stack start. Today a dead master is recovered by hand.
3. **Agent reconnection** — `install.sh agent --reconnect <new-master>`: fetch the new CA, issue a new client cert, update config. The same flow serves master migration.
4. **Dead-agent recovery** — migrate projects from a dead node with volumes restored from backup, plus a bulk `POST /nodes/:id/recover`.
5. **Split DNS on by default** — flip `split_dns_enabled` once the VPS runbook passes ([self-hosted-dns.md](self-hosted-dns.md)).

### Why first
The first three items are each low complexity with their prerequisites already shipped, and backup without restore is a promise, not a feature.

---

## Phase 2: Deploy Safety & Visibility

### Real-time log streaming

Logs are served as fixed tails today; the dashboard polls every 3 seconds. Full streaming for a live tail:

- Dashboard: live log viewer with follow mode
- CLI: `l8b logs -f <project>` (also closes the top item in [cli-fixes.md](cli-fixes.md))
- API: a streaming log endpoint (SSE or WebSocket) on the orchestrator and the agent

### Deploy history & rollback

Keep previous deploys and allow instant rollback.

```
l8b history myapp
# → #3  2026-05-01 10:30  ghcr.io/me/myapp:abc123
# → #2  2026-04-30 15:00  ghcr.io/me/myapp:def456  ← rollback to this
# → #1  2026-04-29 09:00  ghcr.io/me/myapp:789abc

l8b rollback myapp 2
# → Switches to the previous image, keeps volumes intact
```

Most of the groundwork exists: `l8b deploy --image <ref>` already redeploys any registry reference, and the per-node layer inventory knows which uploaded (`sha256:`) images a node still holds. Start by recording the previous image reference per project on every deploy.

Open questions: store previous image references only (lightweight) or full image exports (heavy)? How many deploys to keep — configurable per project? Should rollback also revert `.env` changes? (Default: no — secrets are write-only.)

### Notifications

Event-driven notifications pushed to an external notification router. LiteBin writes to a local outbox and POSTs JSON — no provider code, no channel config. Full plan: [notifications.md](notifications.md).

- Global config (endpoint URL, dedupe window, severity filter); project tags for router-side filtering
- Events: deploy success/failure, agent offline, backup failure — and later liveness, auto-update, and zero-downtime events
- Dashboard: config form, test button, notification log

Build it before Phase 3 so the health features have somewhere to report.

---

## Phase 3: Deploy Health

Zero-downtime deploys, liveness probes, and image auto-update share one prerequisite: a per-project health check. Build that first.

### 3a. Health check configuration

Per project or per service, opt-in:

```
health_check:
  type: http          # http, tcp, docker, none (default)
  path: /health       # for http
  port: 3000          # defaults to the service port
  timeout: 30s        # max wait for healthy during deploy
  interval: 3s        # time between checks
  failures: 3         # unhealthy after N consecutive failures
```

For single-service projects the config can be inferred from the image's `HEALTHCHECK` instruction (already readable through the Docker API); explicit config overrides it. Readiness probing on deploy already exists — this generalizes it into stored, per-project configuration the later items consume.

### 3b. Zero-downtime deploys

Deploy a new version without stopping the current one. Today's flow is stop → pull → start, so every deploy has a gap — and if the new container crashes on start, users see errors until someone intervenes.

For single-service projects:

```
1. Pull new image
2. Start new container on a different port (or with a temp name)
3. Wait for the health check (or roll back)
4. Update the proxy upstream to the new container
5. Old container finishes in-flight requests
6. Stop old container
```

For multi-service compose projects: a rolling update per service in dependency order.

If the new container fails its health check within the timeout: stop it, keep the old one running, leave the proxy pointed at the old one, log the failure, and emit a notification. No traffic disruption. This complements Phase 2's rollback (which covers a bad deploy that *passed* its health check).

Edge cases:

| Scenario | Handling |
|----------|----------|
| New image doesn't exist | Fail before starting the new container; old keeps running |
| New container fails its health check | Automatic rollback; old container untouched |
| Port conflict | Fail; old keeps running |
| Multi-service with dependencies | Update bottom-up (db, then workers, then web) |
| Disk full (can't pull) | Fail before affecting the running container |
| Opted out (default) | Current behavior: stop → pull → start |

### 3c. Liveness probes

Continuous health monitoring for running containers. Docker's restart policy only triggers on process exit; a container that is up but broken (deadlock, exhausted pool, returning 500s) stays "running" and serving errors.

Every 60 seconds, for each running project with a probe enabled: check health; on N consecutive failures restart the container; after `max_restarts` (default 3) consecutive restart attempts, stop, mark the project `unhealthy`, emit a `crash_loop` notification, and leave it for the user. A recovered project emits `unhealthy_recovered`.

One background task in the orchestrator; ~30 checks a minute for 30 projects. No agent-side work.

### 3d. Auto-update Docker images

Periodically check `:latest`-tagged images for a new digest. Pull silently for stopped (sleeping) projects with a warm start; flag updates for running projects and let the user decide. Full plan: [auto-update.md](auto-update.md).

Registry credentials come from the registries feature, so the work is mostly the scheduler, the warm start (which uses 3a's health check), and the dashboard badge.

---

## Phase 4: Preview Environments

Spin up an isolated container for every pull request, with its own subdomain, and remove it when the PR closes.

Everything this needs already ships with LiteBin — GitHub App connect with a signature-verified webhook receiver, the registry push target, project duplication, alias routes, auto-stop — so the work is the PR webhook handling and the preview lifecycle. Access control and the template catalog (both low complexity, both below) can be pulled ahead of it if wanted.

### User Experience

```
1. Link a GitHub repo to a LiteBin project
2. Open a PR → container spins up at pr-42.myapp.l8b.in
3. Push updates to the PR → container rebuilds automatically
4. Comment appears on the PR with the preview URL
5. PR merges/closes → container removed after a configurable delay
```

### Naming

```
pr-{number}.{project}.{domain}     → PR-based (default)
{branch}.{project}.{domain}        → branch-based (optional)
```

PR-based is the default because branch names can contain invalid DNS characters.

### Flow

```
GitHub PR opened / synchronized / closed
       │
       ▼
POST /github/webhook   (exists — extend the receiver, which today handles
                        only App installation events, with pull_request)
  - Verify the signature
  - Resolve the project by repo
  - opened / synchronize: deploy the pre-built image tagged with the PR number
    as project {project}-pr-{n}; route pr-{n}.{project}.{domain};
    post the preview URL as a PR comment; set a short auto-stop (30 min)
  - closed: remove the preview project, its route, and its volumes after
    cleanup_delay_mins (default 60)
```

The webhook receiver never builds images. CI builds and pushes `:pr-{number}` (to the push target or any registry); the webhook deploys that image.

```yaml
# .github/workflows/preview.yml
on:
  pull_request:
    types: [opened, synchronize, closed]

jobs:
  build-and-deploy:
    if: github.event.action != 'closed'
    steps:
      - uses: actions/checkout@v4
      - run: docker build -t ghcr.io/me/myapp:pr-${{ github.event.number }} .
      - run: docker push ghcr.io/me/myapp:pr-${{ github.event.number }}
      - uses: mtsandeep/l8bin-action@v1
        with:
          server: ${{ secrets.L8B_SERVER }}
          token: ${{ secrets.L8B_TOKEN }}
          project_id: myapp-pr-${{ github.event.number }}
          image: ghcr.io/me/myapp:pr-${{ github.event.number }}
```

### Data model

A `previews` table (`project_id`, `preview_id`, `subdomain`, `provider`, `repo_url`, `pr_number`, `branch`, `commit_sha`, `status`) and a per-project `project_github_config` (`repo_url`, `webhook_secret`, `auto_stop_mins`, `cleanup_delay_mins`, `branch_pattern`).

### API

```
POST   /github/webhook                       (extend the existing receiver)
GET    /projects/:id/previews
DELETE /projects/:id/previews/:preview_id
GET    /projects/:id/github/config
POST   /projects/:id/github/config
DELETE /projects/:id/github/config
```

### Dashboard & CLI

- Project card: active preview count badge; expandable preview list with links, status, PR number, commit SHA
- GitHub config modal: repo URL, generated webhook secret, webhook URL
- CLI: `l8b preview list <project>`, `l8b preview delete <project> <id>`

### Edge cases

| Scenario | Handling |
|----------|----------|
| PR force-pushed | Treated as `synchronize` — redeploy the new commit |
| PR reopened | New preview if the old one was cleaned up |
| Multiple PRs | Each gets its own project and subdomain |
| Container limit reached | Reject the preview; comment on the PR |
| Agent down | Queue the preview or fail with a PR comment |
| Webhook arrives before CI pushed the image | Accept a deferred deploy |

### Files

| File | Change |
|------|--------|
| `orchestrator/src/routes/github/webhook.rs` | Handle `pull_request` events |
| `orchestrator/src/routes/manage/` | Preview + GitHub config handlers |
| `orchestrator/src/db/migrations/` | `previews`, `project_github_config` |
| `litebin-common/src/types.rs` | Preview, GitHubConfig types |
| `orchestrator/src/routing_helpers.rs`, waker routes | Preview subdomains |
| `dashboard/src/` | Preview list, GitHub config modal |
| `cli/src/` | Preview subcommands |

---

## Phase 5: Access Control (Maintenance Mode + Password Protection)

Per-project access control with two modes — a 503 maintenance page, or a password entry page — sharing one password backend: an auto-generated admin password plus disposable, expiring passwords. Visitors enter a password once; the cookie holds a random token, never the password. Enforced in Caddy with a `static_response` and a `not` cookie matcher, so there is zero per-request overhead and deleting a password invalidates sessions within a second. Full plan: [access-control.md](access-control.md).

Low complexity, no dependencies. It also gives password protection to demos later.

---

## Phase 6: One-Click Apps (Template Catalog)

Browse a catalog of popular apps and deploy one with a single click. A template is a plain `docker-compose.yml` — no LiteBin manifest — so any compose file from anywhere works. The dashboard parses it in the browser to generate a setup form (env vars, image tags, service toggles), rewrites literal env values to `${VAR}` references, pushes the values through the shipped runtime env API, and deploys through the normal compose pipeline. No server-side template code. Full plan: [template-catalog.md](template-catalog.md).

- Initial scope: pre-built image templates only (postgres, redis, wordpress, n8n, uptime-kuma, …)
- Sources: bundled, paste, upload; a remote catalog and a build server are optional add-ons

---

## Phase 7: Standby Sleep

Today an app with auto-stop sleeps after X idle minutes unconditionally — even when the node has RAM to spare. Standby decouples *eligibility* from *reclamation*: an idle app becomes `standby` (still running) and is only actually slept when node memory crosses a high-water mark, ranked by idle footprint per expected re-wake cost. The wake path stays fast for apps that fit the reserve. One agent-side pressure watcher; the inputs (idle timestamps, per-app RSS, the waker) already exist. Full plan: [standby-sleep.md](standby-sleep.md).

Directly increases what a small node usefully runs — the core promise. It changes the contract from "will sleep at X" to "may sleep at X", so the dashboard wording and docs must say so.

---

## Phase 8: Eject

Export a project as a standalone Docker Compose + Caddy setup, so a user can graduate off LiteBin without a rewrite:

```
l8b eject myapp
#    ├── docker-compose.yml  (app + caddy)
#    ├── Caddyfile           (TLS + routing)
#    ├── .env
#    └── data/               (exported volumes)
```

Use cases: client handover, a move to a server without LiteBin, a portable backup. The flat export bundle (project files, volumes, uploaded images, manifest) already carries everything; Eject adds the generated `docker-compose.yml` and `Caddyfile` and packages the result. `l8b eject myapp [--output dir] [--include-image]`.

---

## Later (unscheduled)

Taken up when asked for, or when the item above it finishes.

| Item | What | Plan |
|---|---|---|
| IPv6 M1b → M2 → M3 | Bracket-safe address helpers; IPv6-only master install with zero manual steps; IPv6 nodes with AAAA records | [ipv6-support.md](ipv6-support.md) |
| Master migration + promote | Move the orchestrator to another server in one operation (`POST /admin/migrate-master`, `install.sh promote`) — largely covered today by export/import bundles | [master-migration.md](master-migration.md) |
| Self-hosted authoritative DNS | DNS without the Cloudflare dependency, reusing the split-DNS sidecar | [self-hosted-dns.md](self-hosted-dns.md) |
| Chunked / resumable transfers | Resume a large volume or image transfer instead of restarting it; raises today's ~20 GB practical ceiling on a 100 Mbps link | — |
| Per-service routes in compose | Declare `routes:` on compose services; project-level path and alias routes already exist | — |
| Distributed services | One VPS per service for a compose project (WireGuard mesh, per-service node assignment) | — |

---

## Ongoing work

Tracked in their own docs; pick items up opportunistically.

| Doc | What |
|---|---|
| [engineering-debt.md](engineering-debt.md) | Correctness fixes (deploy-lock race, janitor stop order, spool GC), typed internal errors, test coverage |
| [cli-fixes.md](cli-fixes.md) | Small CLI improvements, ordered by user impact |
| [mcp-registries.md](mcp-registries.md) | Listing `l8bin-mcp` in public MCP registries |
| [exact-env-path-from-server.md](exact-env-path-from-server.md) | `l8b ship` prints the exact `.env` path instead of two guesses |

---

## Implementation Order

The single list, top to bottom. "Depends on" names items already shipped unless it gives another row's number.

| # | Feature | Phase | Complexity | Depends on | Status |
|---|---------|-------|------------|------------|--------|
| 1 | Restore into an existing project | 1 | Medium | Rustic hooks, flat import | Backend shipped — external-tool integration pending |
| 2 | `install.sh master --restore` | 1 | Low | Litestream S3/R2 | Planned |
| 3 | `install.sh agent --reconnect` | 1 | Low | — | Planned |
| 4 | Dead-agent recovery + `POST /nodes/:id/recover` | 1 | Medium | 1 | Planned |
| 5 | Split DNS on by default | 1 | Low | VPS runbook | Awaiting verification |
| 6 | Real-time log streaming + `l8b logs -f` | 2 | Low–Medium | — | Planned |
| 7 | Deploy history + rollback | 2 | Medium | Image inventory, `l8b deploy --image` | Planned |
| 8 | Notifications (outbox + router) | 2 | Low | — | Planned |
| 9 | Health check configuration | 3 | Medium | — | Planned |
| 10 | Zero-downtime deploys | 3 | Medium | 9 | Planned |
| 11 | Liveness probes | 3 | Low | 8, 9 | Planned |
| 12 | Auto-update Docker images | 3 | Medium | 8, 9; registries | Planned |
| 13 | Preview environments | 4 | Medium | GitHub App, push target, duplication, alias routes | Planned |
| 14 | Access control (maintenance + password) | 5 | Low | — | Planned |
| 15 | One-click apps (template catalog) | 6 | Low | Env API, compose deploy | Planned |
| 16 | Standby sleep | 7 | Medium | — | Planned |
| 17 | Eject | 8 | Medium | Export bundles | Planned |
| 18 | IPv6 M1b / M2 / M3 | Later | Medium | M1a (shipped) | M1a done |
| 19 | Master migration + promote | Later | Medium | 3 | Planned |
| 20 | Self-hosted authoritative DNS | Later | Medium | Split DNS sidecar | Planned |
| 21 | Chunked / resumable transfers | Later | Medium | — | Planned |
| 22 | Per-service routes in compose | Later | Low | Project routes (shipped) | Partial |
| 23 | Distributed services | Later | High | — | Planned |

---

## Growth Path & Graduation

LiteBin covers a project from launch until any single service outgrows one VPS. Beyond that point the user needs replicas, auto-scaling, and load balancing — a fundamentally different problem class (Kubernetes, managed cloud).

### Stage 1: Single VPS, All Services (Today)

All services of a compose project run on one VPS. This is the default and works for most side projects through thousands of users.

### Stage 2: One VPS Per Service (Distributed Services — Later)

Individual services get their own VPS; a compose project with 6–8 services spreads across nodes, still managed as one project. Requires cross-VPS networking (WireGuard mesh) and per-service node assignment, with service discovery through Docker `extra_hosts` — transparent to the app.

### Stage 3: Graduation (Out of LiteBin Scope)

When any single service needs multiple VPS, the user has outgrown LiteBin — the app is successful enough to justify dedicated ops. That is the target, not a limitation: LiteBin takes a project from day 0 to 100K+ users, and Eject (Phase 8) is the clean exit path.

```
Stage 1                    Stage 2                        Stage 3
1 VPS, all services        1 VPS per service              Multiple VPS per service
──────────────             ────────────────               ──────────────────────
solo dev                   dev team + couple ops dev      dedicated ops team
LiteBin today              LiteBin + WireGuard mesh       Graduate → K8s / Cloud
```

---

## Competitive Positioning

### Why LiteBin Over Vercel/Render

| | Vercel | Render | **LiteBin** |
|---|--------|--------|-------------|
| Cost | $20-180/mo | $7-85/mo | **Free (your server)** |
| Server | Theirs, shared | Theirs, shared | **Yours, dedicated** |
| Lock-in | High (proprietary) | Medium | **None (Docker)** |
| Deploy target | Next.js/Node primarily | Any container | **Any container + compose** |
| Multi-service | Limited | Limited | **Full compose** |
| Multi-node | No | No | **Yes (mTLS agents)** |
| Data residency | Their infra | Their infra | **Your server** |
| Sleep/wake | No | No | **Yes** |
| RAM | N/A | N/A | **~58 MB idle (whole platform)** |
| Backup | Their managed | Their managed | **Platform (Litestream) + Project (Rustic)** |

### Why LiteBin Over Coolify/Dokku

| | Coolify | Dokku | **LiteBin** |
|---|---------|-------|-------------|
| RAM idle | ~1.5 GB | ~50 MB | **~58 MB** |
| Builds | **On server** (Nixpacks) | **On server** (buildpacks) | **External** (CI/CLI; the server just pulls) |
| Backup | Manual | Manual | **Platform (Litestream) + Project (Rustic hooks)** |
| Migration | Not supported | Manual guide | **Automated** (node-to-node, cross-master bundles) |
| Maintenance mode / password protection | Not supported | Not supported | Planned |
| Zero-downtime deploy | Partial (not compose) | Yes | Planned |
| Liveness probes | No | No | Planned |
| .env handling | Transferred over wire | N/A (git push) | Write-only over HTTPS, never read back |
| Auto-wake/sleep | No | No | **Yes** |
| Preview deploys | No | No | Planned |
| Multi-node | SSH | No | **Yes (mTLS agents)** |
| Dashboard | Yes | No | **Yes** |

---

## CLI Scope

**Principle:** the CLI covers repeatable workflows; the API covers everything else.

The CLI has around 30 top-level commands (`deploy`, `build`, `ship`, `env`, `dest`, `domain`, `platform`, `backup`, `update`, `mcp`, `setup`, …). Dashboard- and API-only today: registries, migration and duplication, node management (beyond `--node`), custom routes, and capabilities. Deferred CLI fixes live in [cli-fixes.md](cli-fixes.md); new roadmap items add CLI verbs only where a terminal workflow repeats (logs follow, history/rollback, preview, eject).

The agent-facing verbs (`list`, `logs`, `stop`, `start`, `restart`, `url`, `delete`, `env`, plus `init`, `doctor`, `setup`, `domain`, `mcp`) are built, along with a stdio MCP server and device-flow pairing — see [ai-native.md](../topics/ai-native.md). There is no generic `l8b api <method> <endpoint>` wrapper; the MCP tools cover the long tail for agents.

---

## Future Considerations

- **Security hardening** — core-network isolation, per-project networks for single-service apps, read-only FS docs, seccomp/AppArmor profiles, userns-remap, audit logging, disk quotas. Not on the active roadmap. The current baseline (volume translation + `cap_drop ALL` + multi-service per-project networks) is sufficient for litebin's compromised-app containment threat model.
