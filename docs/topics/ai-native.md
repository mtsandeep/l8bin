# AI-Native LiteBin

LiteBin is fully operable by a coding agent: deploy → verify → troubleshoot → set env → restart runs end-to-end with no dashboard visits and no SSH. Given root SSH to a fresh VPS it installs the server too ([llms.txt](../llms.txt), "Installing a LiteBin server"); the owner then sets the admin password and approves the agent in a single browser visit. The recurring loop is 100% agent; one-time trust anchors stay human.

| Done by agent | Done by human |
|---|---|
| Build, deploy, verify healthy | Granting root SSH to a fresh server |
| Install server (`master --domain <domain>`, or `--auto-domain` for the sslip tryout), relay the one-time setup link | Create the admin account (own password) from that link |
| Read logs, diagnose failures | Approve agent pairing (device flow — the page shows the scope asked for) |
| Set/update runtime env | DNS records (platform domain; custom domains — master_proxy mode can't touch arbitrary DNS providers) |
| Restart/stop/start, domains (`l8b domain set`) | Hold secrets (env files / sops keys) |

Entry points: [agents.md](../topics/agents.md) (drop-in AGENTS.md template + MCP wiring), [cli-reference.md](../reference/cli-reference.md) (verbs + flags), [api-reference.md](../reference/api-reference.md) (HTTP surface + scopes).

## Token scopes

`deploy_tokens.scope` is a fixed cumulative ladder: `read < deploy < manage < admin` (ordered in [`litebin-common/src/types.rs`](../../litebin-common/src/types.rs)). Tokens bind to one project (`project_id`, null = global); bound tokens only reach their project's paths. `GET /whoami` reports the active credential: token name, scope, binding (or the session user).

Route groups in [`orchestrator/src/app.rs`](../../orchestrator/src/app.rs) — session-or-token, 401 JSON:

| Scope | Allows | Routes |
|---|---|---|
| `read` | see state | GET `/projects`, `/projects/{id}`, `/stats`, `/logs`, `/deploy-logs`, `/https`, `/disk-usage`, `/env` (masked only), `/nodes`, `/meta`, `/whoami` |
| `deploy` | + ship code | `/deploy` POST/PUT, `/deploy/compose`, `/compose/validate`, `/images/*` |
| `manage` | + operate apps | PUT `/env`, stop/start/recreate, service start/stop/restart, project + service settings, routes, capabilities |
| `admin` | + destructive/platform | project delete, volume deletes, node lifecycle, global settings + DNS/domain ops, system stats, scan |

Rules:

- Token CRUD is session-only — tokens must not mint tokens. `admin` tokens are minted only via a dashboard session, and approving `admin` on the pairing page takes an explicit confirm.
- `GET /settings` is admin-only and carries Cloudflare secrets; `GET /meta` (read) is the safe URL-computation endpoint (`domain`, `dashboard_subdomain`, `poke_subdomain`, `routing_mode`, `version`).
- `POST /projects` binds a session user; deploy endpoints stage projects instead, so token deploys never need it.
- Sessions pass everything (dashboard back-compat). Session-only groups redirect to login (307); agents only touch the scope-guarded groups, which are 401-JSON clean. The OpenAPI spec mirrors this per operation (`security`: session-only, session-or-token, or public).

## Machine output contract

Every CLI command takes `--json` (or `L8B_JSON=1`). Success: one `{"ok": true, ...}` object on stdout, progress chatter on stderr, secrets never serialized. Failure: `{"ok": false, "error": {"message", "hint"}}` with exit 1 — `hint` carries the exact next command/flag.

- `l8b status --wait` exits 0 when the project reaches `running` (or `completed`, for one-shot jobs); a wait timeout exits 1 with `"status": "deploying (timed out waiting)"`. `--healthy` additionally probes the live URL (wake-tolerant) and reports `http_status` + `latency_ms`, exiting 0 only on 2xx. This is the definitive "is it up?" check.
- A `l8b deploy` whose 2-minute poll expires exits 0 with `"status": "deploying"` — the deploy is still running on the server, and exit codes stay reserved for transport/command failures; agents read the field. `l8b status --wait` is the stricter check.
- Result structs ([`cli/src/commands/`](../../cli/src/commands/)) are typed `Serialize` and are exactly what the MCP tools return — one shape, two renderings.

## Runtime env: write-only

No plaintext read-back endpoint exists, by design — a read-back endpoint would turn every leaked token into a full secret dump. Recovery is SSH to your own file.

| Rule | Where |
|---|---|
| GET `/projects/{id}/env` returns masked previews only (`••••••••` — no length or first-char leak) | [`orchestrator/src/routes/env.rs`](../../orchestrator/src/routes/env.rs) |
| PUT (merge/replace) requires `manage`; 0600 service-owned files; 64 KB cap; audit logs keys, never values | same |
| Single-node writes the local `litebin/projects/<id>/.env`; remote nodes go through the agent's `/internal/env` ([`agent/src/routes/env.rs`](../../agent/src/routes/env.rs)) | [`AgentClient::write_env_file`](../../orchestrator/src/nodes/client.rs) |
| Changes apply on next container start/recreate; `pending_apply` is surfaced until then (dashboard modal, CLI output) | same |
| CLI input is file/stdin only (`l8b env push --file <path>` or `--stdin`, with optional `--replace` and `--apply`) — `KEY=VAL` args leak via shell history and transcripts | [`cli/src/commands/env.rs`](../../cli/src/commands/env.rs) |

Recommended agent workflow: commit encrypted env to the repo and run `sops -d env.production | l8b env push <project> --stdin` — plaintext never touches git or the agent's context.

Threat model: transit, read-back, scope abuse, filesystem perms, and audit are defensible; root on the node is not (reads `/proc/<pid>/environ` regardless of storage design). Encrypted-at-rest with a local key is optional future hardening, not current behavior.

## Pairing (`l8b login`)

GitHub-CLI-style device flow ([`orchestrator/src/routes/device_auth.rs`](../../orchestrator/src/routes/device_auth.rs), [`cli/src/auth.rs`](../../cli/src/auth.rs)):

1. Client posts `/auth/device/start` (optionally with the scope it wants) → prints `{server}/connect?code=L8B-XXXXXX` (122-bit device code, 600 s TTL).
2. User opens the URL in a browser where they are logged into the dashboard; the connect page shows the client name and the scope it asked for, a scope selector, optional project binding, and "only approve codes you initiated". The scope asked for is pre-selected; `manage` carries a short notice, and approving `admin` takes a confirm checkbox.
3. Client polls `/auth/device/token` until approved, stores the token.

Logins are stored per server and coexist — no logout dance to switch instances; `server` in `l8b.toml` binds the workspace. CI keeps `L8B_SERVER` + `L8B_TOKEN` env vars. On a server with no admin yet the approval link also carries the setup code, so the same visit creates the account (next section).

Brute-force/spam defenses ([`orchestrator/src/rate_limit.rs`](../../orchestrator/src/rate_limit.rs)): per-IP fixed-window limits — login 10/min, device/start 5/min, device/token 30/min — plus a 100-cap on pending codes; keyed on the last XFF hop (spoof-proof). Guessing is not the threat (122-bit codes, 256-bit tokens); spam is.

## First run: who becomes admin

A fresh server can only be claimed with a one-time setup code, so the first visitor is not the owner by default. The code is 20 characters (~99 bits), stored only as a SHA-256 hash in `settings.setup_code_hash`, and retired as soon as an account exists ([`orchestrator/src/setup_code.rs`](../../orchestrator/src/setup_code.rs)).

| Step | Who | Where |
|---|---|---|
| Issue the code | Orchestrator at startup, or `litebin-orchestrator setup-code` (replaces it) | out-of-band subcommand, no route |
| Print the one-time link `…/?setup_code=<code>` | Installer, at the end of every install | `install.sh`, `install-windows.ps1` |
| Create the admin account with their own username and password | Human, in the browser | `POST /auth/register` — 403 without the code |
| Create `admin` with a generated password | Human at a terminal only: `--create-admin`, or the installer's closing question. Skipped when output is captured | `litebin-orchestrator create-admin` |
| Get an access token | Agent, through pairing the human approves | device flow above |

The MCP `setup` tool folds the code into its approval link: `{"server": url, "setup_code": code}` returns one URL that creates the account and then shows the approval. Nothing reusable ever passes through the agent: no password, no installer-minted token. The terminal check is a guardrail, not a boundary — root on the box can always reset a password.

## `l8b.toml` + `init`

The anchor — `project`, `node`, `server` — plus the optional `active`, `compose`, and named `destinations` that `l8b ship` manages ([ship.md](ship.md)). Port is sticky server-side; there is deliberately no env-file mapping (`deploy --env-file` covers it). Deploys auto-write the anchor keys ([`cli/src/project_config.rs`](../../cli/src/project_config.rs)); commit it, it holds no secrets. Any agent opening the repo discovers "this deploys via LiteBin" with zero arguments.

`l8b init --project <id>` writes it; `--mcp` also emits the workspace `.mcp.json`; `--agents` merges a managed `## Deploying (LiteBin)` section into `AGENTS.md` (idempotent, user content untouched — [`cli/src/agents_md.rs`](../../cli/src/agents_md.rs)).

## MCP server

`l8b mcp` ([`cli/src/mcp.rs`](../../cli/src/mcp.rs)): stdio JSON-RPC 2.0, spawned as a child process per agent session — no port, no daemon. It reads the same stored credential as the CLI; the agent config contains no secrets:

```json
{ "mcpServers": { "litebin": { "command": "npx", "args": ["-y", "l8bin-mcp"] } } }
```

15 tools (`setup`, `deploy`, `status`, `list`, `logs`, `env_list`, `env_push`, `stop`, `start`, `restart`, `url`, `domain_set`, `domain_remove`, `delete`, `doctor`) wrap the CLI verbs and return the same JSON structs. `setup` is a state machine — call it with no arguments and follow `state` + `next`; it pairs auth and binds the workspace (backed by the hidden `l8b __setup`). The npm shim (`l8bin-mcp`) downloads the `l8b` binary on first use (`L8B_BIN` overrides). Registry listings: [mcp-registries.md](../planning/mcp-registries.md).

## Env surfaces

Every surface can set env at deploy time or after; all write the same file.

| Surface | Deploy-time env | Post-deploy env |
|---|---|---|
| `l8b deploy` | `--env-file` — pushed (merge) before the deploy's containers start: up front for an existing project; for a fresh one the deploy stages first, then the env lands and the project starts | `l8b env push --apply` |
| `l8b ship` | "Awaiting runtime configuration" pause: push a local `.env` / start now / pause | same pause on resume |
| Dashboard deploy dialog | env textarea (KEY=VALUE), pushed after staging | — |
| Dashboard project view | — | env modal: masked keys, `pending_apply`, write-only editor; unconfigured projects get "Save & start" |
| Direct file edit | `litebin/projects/<id>/.env` — unchanged | unchanged |

## Design decisions

- No `l8b env set` verb — merge-mode `push` (+ `--replace`) covers it.
- Masking is a constant `••••••••`, never a prefix plus length (no key-length leak).
- GET env sits at `read` scope — the masked-only listing makes it safe.
- Token CRUD is session-only.
- `deploy --env-file` lands the env before the deploy's containers start, so the first start already sees it — pushed up front for an existing project, or between stage and first start for a fresh one.

## Not built (future polish)

OS keyring for stored credentials · `l8b logs -f` streaming · `volumes`/`routes`/`nodes`/`tokens` CLI verbs + the `l8b api` wrapper · `vault://`/`doppler://` secret references resolved at deploy · orchestrator-hosted HTTP `/mcp` endpoint · `doctor` DNS preflight.
