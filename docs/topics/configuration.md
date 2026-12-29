# Configuration

All configuration is done via environment variables in `.env` after install.

## Master (Orchestrator)

| Variable | Default | Description |
|---|---|---|
| `DOMAIN` | *(seeded at install)* | Platform domain (e.g. `example.com` or `apps.example.com`). After install, live value is stored in the DB and editable via Dashboard → Settings. |
| `DASHBOARD_SUBDOMAIN` | `l8bin` | Dashboard served at `{subdomain}.{domain}` (DB-backed after seed) |
| `POKE_SUBDOMAIN` | `poke` | Wake-report endpoint subdomain (DB-backed; no Settings UI) |
| `CADDY_ADMIN_URL` | `unix:///run/caddy-admin/admin.sock` | Caddy admin API: a Unix socket or an `http://` URL. Set in `docker-compose.yml`, which overrides `.env` (the code default is `http://localhost:2019`). See [security.md](security.md#caddy-admin-api) |
| `CADDY_ADMIN_LISTEN` | `unix//run/caddy-admin/admin.sock\|0600` | Where Caddy listens for it at boot; must name the same socket. Set on the `caddy` service |
| `DASHBOARD_UPSTREAM` | `dashboard:80` | Where the orchestrator proxies non-API dashboard-host traffic (SPA) |
| `DATABASE_URL` | `sqlite:./data/litebin.db` | SQLite database path |
| `DOCKER_NETWORK` | `litebin-network` | Docker bridge network shared by all services and app containers |
| `HOST` | `[::]` | Orchestrator bind address |
| `PORT` | `5080` | Orchestrator API port |
| `DEFAULT_AUTO_STOP_MINS` | `15` | Minutes before idle apps are stopped |
| `JANITOR_INTERVAL_SECS` | `300` | Janitor check interval |
| `FLUSH_INTERVAL_SECS` | `60` | How often buffered activity and stats rows are written to SQLite |
| `WAKE_HOLD_SECS` | `2` | How long a request to a sleeping app is silently held (any client) before the class-specific fallback (waiting page / 503). `0` disables holding. Read by both the orchestrator and agents. |
| `HEARTBEAT_INTERVAL_SECS` | `30` | Node health check interval |
| `PUBLIC_IP` | *(auto-detected)* | Override if auto-detection fails (e.g. behind NAT) |
| `ROUTING_MODE` | `master_proxy` | `master_proxy` or `cloudflare_dns` |
| `L8B_DISABLE_HOST_ALIASES` | *(unset)* | `1` disables the `extra_hosts` injection that maps `host.docker.internal` + platform hosts to the host gateway in project containers (NAT hairpin fix) |
| `UPSTREAM_DNS` | *(host resolver)* | Optional override of the split-DNS sidecar's fallback resolvers (comma-separated); the toggle itself lives in Settings → General (see [Domains](domains.md)) |
| `DNS_SIDECAR_URL` | `http://litebin-dns:5380` | Control endpoint of the master's split-DNS sidecar |
| `EXPORTS_DIR` | `./data/exports` | Where export bundles are written |
| `IMPORTS_DIR` | `./data/imports` | Where import bundles are read from |
| `COOKIE_SECURE` | `true` | Marks the session cookie `Secure`. Set `0` only for a plain-HTTP setup |

## Multi-node mTLS (Master side)

Only needed when connecting worker nodes.

| Variable | Description |
|---|---|
| `MASTER_CA_CERT_PATH` | Root CA certificate path |
| `MASTER_CLIENT_CERT_PATH` | Client certificate for mTLS connections to agents |
| `MASTER_CLIENT_KEY_PATH` | Client key for mTLS connections to agents |

## Cloudflare DNS

Only needed when `ROUTING_MODE=cloudflare_dns`. Also configurable via Dashboard -> Settings.

| Variable | Description |
|---|---|
| `CLOUDFLARE_API_TOKEN` | Cloudflare API token with DNS edit permissions |
| `CLOUDFLARE_ZONE_ID` | Cloudflare zone ID for your domain |

## DNS Records

Create **DNS-only** (grey cloud, not proxied) A records in your DNS provider. The records depend on your routing mode:

| Routing Mode | Records to Create | Managed By |
|---|---|---|
| `master_proxy` (default) | `*.{domain}` → master IP | Manual (one wildcard) |
| `cloudflare_dns` | `{DASHBOARD_SUBDOMAIN}.{domain}` → master IP<br>`{POKE_SUBDOMAIN}.{domain}` → master IP | Manual to reach the dashboard for setup; kept in sync automatically afterwards |
| | All app subdomains (e.g. `{project}.{domain}`) | **Automatic** via Cloudflare API |

Specific DNS records always override wildcards — you can keep `mail.` / other hosts on the same zone pointing elsewhere. Apex (`domain.com`) is not covered by `*.domain.com`; use a subdomain as `DOMAIN` (e.g. `apps.example.com`) if you need the apex for something else.

> **cloudflare_dns mode:** Do NOT create a wildcard (`*`) record. It is not needed and will conflict with the per-project records created automatically.

> **Tryout (sslip.io):** No DNS setup. Full features work; Let's Encrypt may fail. Change to a real domain later in **Dashboard → Settings**.

## Agent (Worker node)

Agent-specific variables carry the `AGENT_` prefix; the others reuse the master's names. Set these on the agent, not on the master.

| Variable | Default | Description |
|---|---|---|
| `AGENT_CERT_PATH` | `/etc/litebin/certs/agent.pem` | Agent's server certificate for mTLS (required; the installer mounts it at `/certs/agent.pem`) |
| `AGENT_KEY_PATH` | `/etc/litebin/certs/agent-key.pem` | Agent's server key for mTLS (required; the installer mounts it at `/certs/agent-key.pem`) |
| `AGENT_CA_CERT_PATH` | `/etc/litebin/certs/ca.pem` | CA cert to verify orchestrator (required; the installer mounts it at `/certs/ca.pem`) |
| `AGENT_CONTAINER_NAME` | `litebin-agent` | The agent's own container name |
| `AGENT_CADDY_CONTAINER_NAME` | `litebin-agent-caddy` | Name of the agent's Caddy sidecar container |
| `AGENT_PORT` | `8443` | Agent API listen port; the installer publishes it on the host as `5083` |
| `AGENT_PUBLIC_IP` | *(auto-detected)* | Override if behind NAT |
| `AGENT_CADDY_ADMIN_URL` | `unix:///run/caddy-admin/admin.sock` | Local Caddy admin API (the installer's value, set on the container; the code default is `http://localhost:2019`) |
| `AGENT_UPLOAD_PORT` | `8445` | Loopback listener for direct chunked uploads (reached by the agent Caddy on `:443` via `/__l8b_upload/*`; not exposed on the host) |
| `AGENT_BACKUP_PORT` | `8446` | Internal backup job server (Docker network only, reached by the agent Caddy via `/__l8b_backup/*`; not exposed on the host) |
| `DOCKER_NETWORK` | `litebin-network` | Same as the master's |
| `DEFAULT_MEMORY_MB` | `1024` | Baseline memory limit for app containers; deploys carry the platform defaults from Settings, which win |
| `DEFAULT_CPU_LIMIT` | `1.0` | Baseline CPU limit, same rule |
| `FLUSH_INTERVAL_SECS` | `60` | Same as the master's |
| `DNS_BIND_IP` | *(Docker bridge gateway)* | Host IP the split-DNS sidecar binds port `53` on and answers with |
| `L8B_DISABLE_SPLIT_DNS` | *(unset)* | Agent-only opt-out of the split-horizon DNS sidecar (`1` = off; useful on `master_proxy` nodes where it only forwards). The master is toggled from the dashboard. |
| `L8B_DISABLE_HOST_ALIASES` | *(unset)* | Same as the master's kill-switch for the extra_hosts injection |
| `UPSTREAM_DNS` | *(host resolver)* | Same as the master's, for this node's sidecar |

## CLI

The CLI (`l8b`) uses these environment variables. Set them directly or use `l8b config set`.

| Variable | Description |
|---|---|
| `L8B_SERVER` | LiteBin server URL |
| `L8B_TOKEN` | Deploy token for CI/CD |

### Config file locations

| Platform | Path |
|---|---|
| Linux | `~/.config/litebin/config.toml` |
| macOS | `~/Library/Application Support/litebin/config.toml` |
| Windows | `%APPDATA%\litebin\config.toml` |

### Config priority (highest first)

1. CLI flags (`--server`, `--token`)
2. Environment variables (`L8B_SERVER`, `L8B_TOKEN`)
3. The active destination (`l8b dest use`)
4. `l8b.toml` in the project directory (`server`)
5. Stored logins in `config.toml` — one entry per server. With several servers stored and nothing above naming one, the command refuses and lists them.
