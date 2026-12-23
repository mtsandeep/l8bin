---
status: ongoing
---
# Engineering Debt

Internal code-quality work — no user-facing behavior.

| Item | Status |
|---|---|
| Transfer spool GC + agent-side same-node duplicate | Open — known limitation |
| Correctness: deploy-lock race, janitor stop ordering, swallowed writes | Open |
| Typed API errors | Partial — one API error shape shipped; internal errors still erased |
| Split run_service_container / start_services | Deferred — take when touching those files |
| SQL status-literal safety | Not started (59 statements) |
| Small code-quality items | Partial |
| Agent + CLI test coverage | Partial (agent still thin: 9 tests) |
| Project backup follow-ups | Open — revisit backup cleanup/efficiency |

---

## Transfer spool GC + agent-side same-node duplicate

**Status: Open — known limitation**

### Crash-orphaned spool files (contain `.env`)

In-process cleanup is complete at every step: reroot spools are deleted after rewrite/consumption, export payload spools after bundling, import entry spools after transfer, `.part` files are renamed on success, helper containers are always removed, leaked transfer-helper *containers* are reaped at boot, and upload sessions are garbage-collected periodically. Two gaps remain, and both can hold `.env`:

1. An orchestrator crash mid-transfer leaves spool tars in `data/tmp/` (reroot in/out, export payload, import entry spools). Boot only *creates* that directory (`orchestrator/src/main.rs`); nothing sweeps it.
2. A crash mid-export leaves a hidden `.{project}.part-{uuid}` staging directory in `exports/`. The success path and the inline error path remove it; a crash does not.

**Fix (~40 lines):** boot-time sweep — delete everything in `data/tmp/` (nothing is mid-transfer at boot, safe by construction) and `.part-*` entries in `exports/`.

### Same-node duplicate on an agent: double network hop

Duplicating a project to the node it already runs on relays agent → master → agent (volumes and images stream through master memory; the project dir spools on the master for the reroot). Correct but wasteful; each payload is bounded by the 30-minute stream timeout, so large same-node duplicates are where it bites. Local-node same-node duplicates are already direct.

**Fix (~200–300 lines, medium):** move `copy_engine::reroot` into `litebin-common`; add agent `POST /volumes/self-transfer` (export → agent-local spool → reroot → import, all on the agent); the master's duplicate path calls it when source, target, and project are all the same agent.

---

## Correctness / reliability fixes

| Item | Where | What |
|---|---|---|
| **Deploy lock dropped before spawn** | `routes/deploy/single/core.rs` (`execute_deploy`), `routes/deploy/compose/persist.rs` | The permit is handler-local and the heavy work spawns without it, so the waker's lock check sees "free" and races container mutations. Single-service: the permit drops when the handler returns its response. Compose: the permit is acquired *inside* `persist_compose_deploy`, which returns before the deploy task is spawned. Fix: `acquire_owned` and move the `OwnedSemaphorePermit` into the spawned task. |
| **Janitor flips status before stopping containers** | `sleep/janitor.rs` | Status goes to `Stopped` (then routes are resynced) before containers are stopped. Container IDs are pre-loaded, and container-stop errors are isolated per project — but a `?` on the status transition, route resolution, or route sync still aborts the sweep and strands already-flipped projects whose containers keep running. Stop before/with the flip; isolate the remaining errors. (Boot-time reconciliation of stale `stopping` / `deploying` rows is done.) |
| Swallowed writes diverge state | `routes/settings.rs` (service limit sync), `github/project_link.rs` (superseded-token deletes — security-adjacent), agent `multi_service.rs` network connects, `recreate.rs`, `deploy/compose/local.rs` | `let _ =` on DB/status writes. Log at minimum; decide case-by-case which need real failure handling. |
| Waker hot path | agent `caddy.rs` / `wake.rs`, orchestrator `waker/helpers.rs` | Sync fs reads + full compose re-parse per request; new mTLS client per visitor request. Cache the parsed plan (mtime key), pool the proxy client. Re-measure the request path before extracting. |
| Boot sequence duplication | orchestrator/agent `main.rs` | Duplicated boot logic; the orchestrator's upload GC ignores shutdown and races `db.close()`. Extract `litebin-common::boot`. |
| Token mint duplicated across domains + weak agent secret | `deploy_tokens.rs`, `github/mod.rs`, `device_auth.rs`, `upload.rs`, `project_backup.rs`; `routes/nodes/mod.rs` | One `mint_token()` in `litebin-common`. The agent HMAC secret is still `sha256(uuid)` (~122 bits) — generate it from 32 random bytes. |

---

## Typed API errors (anyhow → thiserror + ApiError)

**Status: PARTIAL**

### Context

Crate-internal errors use `anyhow::Error` with `bollard::Error` and `sqlx::Error` erased via `.into()`. Callers that need to distinguish error cases (e.g. 404 vs 500) downcast. `thiserror` is a workspace dependency and `compose-bollard` already has a typed `ComposeError`, but `DockerManager` still returns `anyhow` and `ComposeError` is erased back to anyhow in `litebin-common/src/compose_run.rs` — an unparseable compose silently reads as "no public service" in a Caddy route rebuild.

### Current Pattern (to replace)

```rust
// DockerManager methods — all return anyhow
pub async fn stop_container(&self, id: &str) -> anyhow::Result<()> { ... }

// Callers classify errors via downcast
match DockerErrorKind::from_anyhow(&e) {
    DockerErrorKind::NotFound => ...,
    _ => ...,
}
```

### Target Pattern

```rust
#[derive(thiserror::Error, Debug)]
pub enum DockerError {
    #[error("container not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("docker API error: {0}")]
    Api(#[from] bollard::errors::Error),
    #[error("docker connection error: {0}")]
    Connection(#[from] std::io::Error),
}

// Methods return typed errors
pub async fn stop_container(&self, id: &str) -> Result<(), DockerError> { ... }

// Callers match directly
match docker.stop_container(id).await {
    Err(DockerError::NotFound(_)) => ...,
    Err(e) => ...,
}
```

### Scope

| Error type | File(s) | Impact |
|---|---|---|
| `DockerError` | `litebin-common/src/docker/` | All `DockerManager` methods |
| `DbError` | `orchestrator/src/` | SQL queries + UNIQUE constraint detection |
| `CloudflareError` | `litebin-common/src/cloudflare.rs` | DNS API calls |

### Considerations

- `DockerManager` methods are called from axum handlers that return `Result<_, ApiError>` — these already use `map_err` for error mapping, so the change is mostly mechanical.
- `DbError` would replace the `is_unique_constraint()` helper in `validation.rs` with a `DbError::UniqueConstraint` variant.
- `CloudflareError` would replace the `code == Some(81057)` check with `CloudflareError::DuplicateRecord`.
- The orchestrator → agent HTTP calls use `reqwest` — these already have a minimal typed error (`AgentClientError` in `orchestrator/src/nodes/client.rs`, see [Agent API](../dev/development.md)). Fold it into the fuller `ClientError` design.
- The HTTP side is done: every handler returns `litebin_common::error::ApiError` — one error shape for the whole API. What is left is above it: `From<DockerError> for ApiError` so a Docker failure keeps its kind (NotFound → 404) instead of becoming an opaque 500, and the same for `DbError` in place of the string-prefix match in `From<sqlx::Error>`. Agent side: every Docker failure still flattens to an opaque 500, NotFound → 200 exists in exactly one handler, and the same failure maps to 500 / 502 / 503 depending on the handler.

### Priority

Medium — code quality and ergonomics only (no behavioral changes). The remaining value is typed internal errors.

---

## Split run_service_container / start_services

**Status: DEFERRED — take when touching these files anyway**

### Context

Two functions remain oversized — the two highest-risk units in the codebase, each needing hundreds of lines of context to change safely:

| Function | Location | Size | Why it's risky |
|---|---|---|---|
| `run_service_container` | `litebin-common/src/docker/container/run.rs` | ~410 lines | Interleaves port bindings, raw-ports policy, socket sanitization, security overrides, compose-vs-single create paths, startup stabilization, mapped-port resolution |
| `start_services` | `orchestrator/src/routes/manage/multi_service/start.rs` | ~380 lines | Level-by-level `JoinSet` scheduling, per-service fast-path/recreate task, proxy loopback verification, several near-identical rollback blocks, DOCKER_HOST rewrite |

These are stateful, unlike a plain extraction of sequential handler code: the loop bodies mutate shared `Arc<Mutex<…>>` trackers and the closure captures several locals. Extraction means threading that state through a small context struct per function. Some decomposition already exists (`build_run_plan`, `apply_docker_observe`, `ensure_networks`, `rollback_start`); the pieces below are what is still missing.

### Target Pattern

For `run_service_container`, split along its natural seams into helpers on `DockerManager` or free functions in `run.rs`:

- `compute_port_bindings(&RunServiceConfig) -> Result<PortPlan>` (public port, proxy loopback, raw ports, reserved-port policy)
- `apply_security_overrides(host: &mut HostConfig, limits: ResourceLimits)`
- `build_compose_create_body(...)` / `build_single_create_body(...)` (the two paths share only the overrides)
- `resolve_mapped_port(...)` (the non-fatal inspect-and-warn tail)

For `start_services`, extract the per-service task closure into `start_one_service(...)`, and unify the rollback blocks (proxy-inspect failure, task failure, panic) into one `rollback_and_mark(...)` helper parameterized by whether to stop containers first. A failed start cleans up after a panicked service — re-read the blocks before extracting to account for that cleanup.

### Considerations

- Behavior-preserving, but concurrency code — do it under the existing test suite plus the agent live tests (`cargo test -p litebin-agent -- --ignored`) run before and after.
- Do the two functions as separate efforts; `run_service_container` first (fewer moving parts, pure construction logic dominates).

### Priority

Medium — no current pain, but every future feature touching ports, security policy, or orchestration lands in these two bodies.

---

## SQL status-literal safety

**Status: NOT STARTED**

### Context

Hundreds of inline `sqlx::query` calls across the orchestrator. Two classes of silent failure are possible today:

1. **Typo'd SQL or column names** — caught only at runtime, per call site.
2. **Hand-written status literals** — 59 SQL statements embed strings like `'running'`, `'deploying'`, `'stopping'` in WHERE / IN / CASE clauses while a `ProjectStatus` enum exists. A typo (`'runing'`) compiles, matches nothing, and fails silently.

### Current Pattern

```rust
// literal duplicated between SQL and the enum's Display
"SELECT ... WHERE status = 'running' AND auto_stop_enabled = 1"
sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE id = ?")
```

### Target Pattern

**Step 1 (cheap, do first):** every status literal in SQL goes through the enum — either bind `ProjectStatus::Running.to_string()` as a parameter instead of inlining, or add `impl ProjectStatus { pub const fn as_str(&self) -> &'static str }` and use named constants in SQL. Zero behavior change; grep-auditable (`grep "'running'"` must return nothing).

**Step 2 (optional, larger):** adopt sqlx compile-time checked macros (`query!` / `query_as!`) for the orchestrator. Requires a `DATABASE_URL` (or an offline `sqlx prepare` cache committed for CI) pointed at a migrated SQLite file. Catches column / typo / type errors at build time across every call site.

### Scope

| Piece | Notes |
|---|---|
| Status-literal purge | ~59 statements; mechanical |
| `ProjectStatus::as_str` | `litebin-common` `types.rs`; `ProjectStatus` has `Display` but no `as_str` today |
| sqlx offline cache (step 2) | `.sqlx/` directory committed; CI already has `--locked`-style discipline to extend |

### Considerations

- Step 2 changes every call site's macro name; do it per-module over time, not big-bang.
- Some queries build dynamic SQL (stats, reconciliation) — those stay runtime-checked by nature.
- SQLite schema lives in embedded migrations (`sqlx::migrate!`), so the prepare cache must be regenerated when migrations change — add a CI check that `cargo sqlx prepare --check` passes.

### Priority

Low-medium — step 1 is cheap and worth doing opportunistically; step 2 only when touching SQL-heavy code anyway.

---

## Small code-quality items

**Status: PARTIAL — pick items off opportunistically; retire each row when done**

None are bugs today; all are seams that make future work harder than it should be.

| # | Item | Where | Why |
|---|---|---|---|
| 1 | Clock seam: ~300 inline `Utc::now()` / `Utc::now().timestamp()` calls → an injectable clock (fn pointer or trait on AppState/AgentState) | `orchestrator/src/sleep/janitor.rs`, `nodes/heartbeat.rs`, `routes/` timestamp binds; agent `agent_auth` freshness is already central | Time-dependent logic (janitor idle timeouts, HMAC freshness windows, last_active_at) becomes unit-testable |
| 2 | Retry/backoff helper for transient agent HTTP calls | `litebin-common` (next to `agent_auth`) | Callers do one-shot requests; a blip mid-deploy surfaces as a user-facing 503 instead of a retry. Only heartbeat has backoff today. |
| 3 | Dependabot/Renovate config | `.github/dependabot.yml` | Lockfile is committed; automated bump PRs run the full CI gate (cargo + pnpm for dashboard) |
| 4 | Delete dead exports: `types.rs` `project_data_dir`, `proxy.rs` `wants_json` | `litebin-common` | Zero workspace callers |
| 5 | `spawn_log_watcher` has no shutdown/backoff | `litebin-common/src/docker/container/sidecar.rs` | Reconnects every 10 s forever once spawned; a bounded variant exists in `heartbeat.rs` |
| 6 | Rate limiter never evicts; no-XFF requests exempt | `orchestrator/src/rate_limit.rs` | The per-IP `DashMap` grows for the process lifetime |
| 7 | Deploy log buffers uncapped; cleared only on success | `orchestrator/src/routes/deploy/logs.rs` | Failed and panicked deploys leak their buffer until the next success; long deploys buffer without limit |
| 8 | Proxy retries replay non-idempotent bodies; `"litebin-agent:8444"` literal ×10 | `litebin-common/src/waker.rs`; `orchestrator/src/cloudflare_router/caddy_config.rs` | `proxy_with_retry` re-sends the buffered method + body on 502 (POST double-submit); the `AGENT_WAKE_UPSTREAM` constant exists only agent-side |
| 9 | One ad-hoc `reqwest::Client::new()` left in the agent | `agent/src/routes/waker/multi_service.rs` | Everything else uses the shared `proxy_client` from `net::client_builder()` |

### Considerations

- Items 1 and 2 interact: the retry helper should take the clock seam, so tests can fast-forward backoff.
- Item 3 should group updates (weekly cargo batch + weekly pnpm batch) to avoid PR spam.

### Priority

Low individually; items 1, 2, and 5 pay back soonest.

---

## Agent + CLI test coverage

**Status: PARTIAL (orchestrator and shared crates healthy; agent still thin)**

### Context

| Crate | Tests | State |
|---|---|---|
| orchestrator | 344 | Integration (in-memory SQLite + real migrations) + unit; healthy |
| litebin-common | 170 | Unit + proptest; healthy |
| cli | 76 | Adequate |
| compose-bollard | 61 | Unit + proptest; healthy |
| agent | 9 | Still the gap — owns container lifecycle (waker, Caddy surgery, rollback) with essentially no CI coverage |

The agent's deploy path (`batch_run/prepare.rs`, `execute.rs`) contains the highest-risk pure logic in that crate — proxy reuse/replacement decisions, host-network authorization, partial-redeploy targeting, resource-override application — and `prepare.rs` has no unit tests of its own; the only tests that exercise it need a real Docker engine.

### Current Pattern

Live-only testing: the agent's decision logic is only exercised through `#[ignore]`d end-to-end Docker tests; nothing runs in CI.

### Target Pattern

- Extract pure decision functions where they're entangled with I/O (most already are pure after the batch_run module split).
- Unit-test them against fixtures: proxy reuse matrix (granted / not-granted × host-observers × partial / full), host-network gate, target-set expansion, resource override precedence (compose < dashboard override < global default).
- Add `cargo-llvm-cov` as a documented local tool (not a CI gate initially) so gaps are visible: `cargo llvm-cov --workspace --ignore-filename-regex 'tests\.rs|main\.rs'`.

### Scope

| Area | Files | Tests to add (est.) |
|---|---|---|
| Agent plan decisions | `agent/src/routes/containers/batch_run/prepare.rs` | 8–12 unit tests |
| Agent rollback helpers | `batch_run/rollback.rs`, `types.rs` | 2–3 |
| Agent metadata/scan handlers | `metadata.rs`, `scan.rs` | 3–4 |

### Considerations

- The `prepare.rs` phases take `&AgentState` — prefer refactoring the pure parts to take plan values only; avoid mocking Docker.
- Live tests stay as-is (`--ignored`, local-only, documented in development.md); they remain the end-to-end check.
- Coverage numbers are directional only — don't gate CI on a %.

### Priority

Medium-high — the agent is the least-tested crate despite owning container lifecycle.

---

## Project backup follow-ups

**Status: Open — revisit backup cleanup/efficiency**

Remaining items after the backup hardening pass:

- Full archives for agent projects still pack through master (`agent → master → manager`); a direct agent export path is a follow-up.
- Restore/import to agent nodes still uploads through master (`manager → master → agent`); a token-gated direct agent import is a follow-up.
- Uploaded images are re-exported/captured every backup even when unchanged; consider caching by digest.
- Manager hard-kill leftovers (`data/tmp` `.part`, `data/restore/*` work dirs) need an age-based startup sweep.
- Local backups copy project + volumes into a stage every run; reflink/direct-mode is a larger tradeoff.
- Remove the legacy master `/project-backup/projects/{id}/images` fallback after old nodes are retired.
- Revisit docs/scope for `backup-infra/docker/litebin-backup` (external manager) alongside this repo.
