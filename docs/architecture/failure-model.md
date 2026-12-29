# Failure Model

How LiteBin handles failures at every layer. What breaks, what degrades, and what keeps working.

---

## Component Failures

### Master (Orchestrator) Goes Down

| Capability | Impact | Recovery |
|---|---|---|
| Deploy new apps | Broken — no API | Restart orchestrator |
| Dashboard access | Broken — no API | Restart orchestrator |
| Agent heartbeat | Agents detect master is unreachable, continue autonomously | Master comes back, heartbeats resume |
| Wake sleeping apps (Mode A) | Broken — waker runs on orchestrator | Restart orchestrator |
| Wake sleeping apps (Mode B) | **Works** — agent handles wake locally | Automatic |
| Serve running apps (Mode A) | **Works** — Caddy on master continues proxying | Automatic |
| Serve running apps (Mode B) | **Works** — agent Caddy handles traffic independently | Automatic |
| Auto-stop idle apps | Broken — janitor runs on orchestrator | Restart orchestrator |
| Activity tracking (Mode A) | Broken — log tailer runs on orchestrator | Restart orchestrator |
| Activity tracking (Mode B) | Agents continue tailing logs but can't report to master | Master comes back, agents resume reporting |
| TLS certificate provisioning | **Works** in Mode B — agent issues/renews certs via its own `/internal/caddy-ask` (loopback), no master contact. Broken in Mode A (master terminates TLS) | Automatic (Mode B) |
| Cloudflare DNS management | Broken — no API calls | Restart orchestrator |

**Key takeaway:** In Mode B, a master outage is nearly invisible to users. Agents serve running apps, wake sleeping apps, and route traffic independently. The only things that break are deploy and management operations.

### Agent Goes Down

| Capability | Impact | Recovery |
|---|---|---|
| Apps on that agent | Unreachable | Agent restarts, containers restart, Caddy rebuilds |
| Heartbeat | Orchestrator marks node `offline` after 3 missed heartbeats (~90s) | Agent restarts, heartbeat resumes, status → `online` |
| Master Caddy routes | Routes to agent IP return 502 → orchestrator waker shows the waiting page (503) | Agent comes back, next request succeeds |
| Cloudflare DNS records | Records still point to agent IP (DNS not removed on agent failure) | Manual cleanup or agent reconnect |
| Other agents | Unaffected | N/A |
| Local node apps | Unaffected | N/A |

### Caddy Goes Down (Master)

| Capability | Impact | Recovery |
|---|---|---|
| All app traffic (Mode A) | Broken — no TLS termination, no routing | Docker restarts Caddy (restart policy: `unless-stopped`) |
| All app traffic (Mode B) | **Unaffected** — agents handle their own traffic | N/A |
| Dashboard | Broken — no reverse proxy | Docker restarts Caddy |
| Orchestrator | Unaffected — runs independently | N/A |

### Caddy Goes Down (Agent)

| Capability | Impact | Recovery |
|---|---|---|
| App traffic to that agent (Mode A) | Master Caddy gets 502 → shows error page | Docker restarts agent Caddy |
| App traffic to that agent (Mode B) | Broken — no TLS, no routing | Docker restarts agent Caddy |
| Agent wake handler | Broken — catch-all won't work without Caddy | Docker restarts agent Caddy |
| Agent API | Unaffected — separate process on port 5083 | N/A |

### Database Corruption

| Capability | Impact | Recovery |
|---|---|---|
| All operations | Broken — SQLite returns errors | Restore from backup (`data/litebin.db`) |

SQLite WAL mode is resilient to crashes — uncommitted transactions are rolled back automatically. The most common "corruption" is a full disk, not actual data loss.

**Prevention:** SQLite's WAL mode (`PRAGMA journal_mode=WAL`) provides crash safety with good performance. The orchestrator runs `PRAGMA busy_timeout=5000` to handle concurrent access gracefully.

---

## Network Failures

### Master Can't Reach Agent (mTLS)

| Symptom | Cause | Fix |
|---|---|---|
| `agent unreachable` in logs | Firewall blocking port 5083 | Open port 5083 on agent (OS firewall + cloud firewall) |
| Connection timeout | Agent IP changed (NAT, DHCP) | Update agent IP in dashboard or set `AGENT_PUBLIC_IP` |
| TLS handshake failure | Cert mismatch (regenerated certs, old agent certs) | Run `bash -s agent --update-certs` |

### Agent Can't Reach Master

| Symptom | Cause | Fix |
|---|---|---|
| Wake-report fails | Master down or unreachable | Fire-and-forget — agent continues serving traffic, retries on next wake |
| Heartbeat fails | Master down or DNS resolution failure | Agent continues autonomously, reconnects when master is back |

### DNS Misconfiguration

| Symptom | Cause | Fix |
|---|---|---|
| Wildcard not resolving | Missing `*.{domain}` A record | Create wildcard DNS record (Mode A) |
| Subdomain not resolving | Cloudflare API token expired or zone mismatch | Check `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ZONE_ID` |
| TLS cert failure | Domain doesn't match cert | Caddy will provision new cert via Let's Encrypt |

---

## Wake Failure Paths

The full wake flows (single-flight locking, timelines, agent autonomy) live in [Scale-to-Zero](scale-to-zero.md); this section covers only the failure outcomes.

| Failure | Recovery |
|---|---|
| Container image doesn't exist | Error page, 30s retry, then 60s lock expiry, then fresh attempt |
| Container fails to start | Same — error page, retry cycle |
| Request body over 10 MiB while the app is asleep or waking | `413`. The waker buffers the request to replay it, and refuses what it cannot hold |
| Docker daemon unresponsive | Wake times out (60s; 300s for a remote compose stack), error page, retry cycle |
| Port conflict on restart | Orchestrator auto-assigns new port (`host_port=0`) |
| Master down during agent wake (Mode B) | Agent serves traffic autonomously; wake-report is fire-and-forget, master reconciles DB from the next heartbeat/wake-report |

### Docker Daemon Restarts (Port Drift)

When Docker restarts, ephemeral port bindings (`host_port=0`) may change. This is handled differently per mode:

| Mode | Handling |
|---|---|
| Mode A (local) | Orchestrator waker inspects actual port via Docker API, updates DB, resyncs Caddy |
| Mode A (remote) | `docker start` preserves original port binding. If stale, falls back to `docker recreate` with new auto-assigned port |
| Mode B | Agent waker uses `docker start` (preserves port). If container gone, `rebuild_local_caddy()` discovers running containers from Docker API with correct ports |

---

## Concurrency Edge Cases

### Concurrent Requests During Wake

Single-flight dedup via `project_locks` (Rust `DashMap`) plus a per-project `WakeGuard`. All concurrent visitors hold on the same guard and are served when the app accepts connections (silent hold `WAKE_HOLD_SECS`, default 2s → proxied response; slower → waiting page + long-poll). API clients are held for the same budget, then get `503 + Retry-After`. Only one background wake task runs per project.

### Concurrent Deploys to Same Project

Per-project lock (`AppState::lock_project`), held until the deploy finishes, background work included. A second deploy waits for the first, so its request stays open until then. Starts, stops, recreates, wakes and the janitor take the same lock.

**Not covered:** deleting a project does not take the lock. A deploy checks that its project still exists before it creates a container, which narrows the window but does not close it.

### Failed Deploys

Images are pulled before any container is removed. When a pull fails, the old version keeps serving; the project shows `error` until the next status sync finds its containers running. A failure after the pull (create, start, readiness) happens once the old container is gone, so the app is down until the next successful deploy.

### Janitor vs Wake Race

| Scenario | Result |
|---|---|
| Janitor reaches a project while a wake or deploy runs | The project is locked, so the janitor skips it until the next sweep |
| A request arrives while the janitor stops the project | The janitor holds the lock until the containers are down. The visitor gets the loading page, and the retry wakes the project |
| Project is used between being listed as idle and being stopped | The janitor re-reads the project under the lock and leaves it running |
| Janitor and wake both try to update `last_active_at` | SQLite serializes writes. No conflict — both are `UPDATE` statements with the same effect |

---

## Degradation vs Failure

Some conditions don't cause hard failures but degrade gracefully:

| Condition | Degradation | User sees |
|---|---|---|
| Agent unreachable (heartbeat) | Orchestrator marks node `offline`, image stats timeout | Dashboard shows node as offline, image stats page may be slow |
| Cloudflare API rate limit | DNS record creation delayed | App deployed but DNS may take longer to propagate |
| Disk full | SQLite writes fail, container creation fails | Error pages, deploy failures |
| High memory on VPS | Apps die first (fattest first); the stack survives by design — see [Resource Protection](resource-protection.md) | Fattest app killed (502 + auto-wake), dashboard stays usable |
| Container exceeds memory limit | Docker kills the container (OOM) | 502 error page, auto-wake on next request |

See [Troubleshooting FAQ](../topics/faq.md) for debugging steps for specific failure symptoms.
