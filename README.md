# LiteBin | L8Bin

> **Built for side projects, not SLAs.** Your demos, previews, and portfolio apps — actually running, on your own domain, on a VPS you already pay for.
>
> → [l8bin.com](https://l8bin.com) for the full picture.

Self-hosted App Manager. Deploy single or multi-service apps from your dashboard, CLI, or GitHub Actions — with volume persistence, custom routing, and automatic HTTPS.

<p align="center">
  <img src="landing/public/social-preview-brand.png" alt="LiteBin" width="800">
</p>

## Why LiteBin

Cloud hosting platforms are great until you check the bill for side projects you built months ago. Self-hosted PaaS platforms are built for production workloads — customer-facing apps that need uptime guarantees, multi-tenant isolation, and rollback safety. Your weekend demo doesn't need that overhead.

LiteBin runs on **one or more VPSes** ($5-10/mo) and sleeps apps when nobody's looking. No per-app fees, no credit card on file, no vendor lock-in. Deploy from your laptop or GitHub Actions — your Docker image runs as-is, behind your own domain, with automatic HTTPS.

It's built for engineers who want their side projects, demos, and portfolio apps **actually running** — not just committed to a repo or sitting in a local Docker container.

## Design Decisions

| Choice | Why |
|---|---|
| **Rust** (orchestrator, agent, CLI) | Single binary, low memory, fast cold starts, reliable long-running services |
| **Caddy** (reverse proxy) | Dynamic config via admin API, automatic HTTPS, JSON config pushed programmatically |
| **SQLite** (WAL mode) | Zero ops, single-file, fast enough for this scale — no Postgres to manage |
| **Docker** (runtime) | Standard container format, works with any registry, familiar tooling |
| **Docker Compose** (multi-service) | Deploy multi-container apps from `docker-compose.yml` — per-project networks, dependency-ordered startup, selective service rebuilds |
| **No Kubernetes** | LiteBin manages 1-50 apps on 1-5 servers. K8s adds complexity with no benefit at this scale |
| **Scale-to-zero for web apps** | Idle web projects can sleep and wake on HTTP requests, saving resources without losing on-demand availability |

More rationale in [Design Decisions](docs/architecture/decisions.md).

## Routing Modes

LiteBin has two routing modes, switchable from the dashboard at any time:

**Master Proxy** (default) — All traffic flows through the master server. Simple setup: one wildcard DNS record. Trade-off: master sees 2x bandwidth (proxies both directions).

**Cloudflare DNS** — DNS points directly to agent nodes. Each agent handles its own traffic independently. Trade-off: requires a Cloudflare account. The key advantage: **agents continue serving traffic even if the master is down.**

See [Architecture](docs/architecture/architecture.md) for the full breakdown, and [Configuration → DNS Records](docs/topics/configuration.md) for the records each mode needs.

## Quick Start

```bash
# Interactive — asks what to install
curl -fsSL https://l8b.in | bash

# Master server (orchestrator + dashboard + Caddy)
curl -fsSL https://l8b.in | bash -s master

# Agent
curl -fsSL https://l8b.in | bash -s agent

# CLI only
curl -fsSL https://l8b.in | bash -s cli
```

All downloads are SHA-256 verified against the release's `checksums.txt`. To pin a specific version instead of installing `latest` (reproducible installs, rollbacks, version-matching a new agent to an existing master):

```bash
curl -fsSL https://l8b.in | L8B_VERSION=v0.4.2 bash -s master
```

`l8b.in` always serves the installer from the latest **stable** release. To run the installer from a specific tag (e.g. while soak-testing a beta), append the tag:

```bash
curl -fsSL https://l8b.in/v0.4.30-beta.1 | bash -s master
```

Starting with **v0.5.0**, master/agent/dashboard installs use published Docker images. Older releases need their own legacy installer; the v0.5.0 installer rejects them with the exact command:
```bash
curl -fsSL https://l8b.in/v0.4.43 | L8B_VERSION=v0.4.43 bash -s master
```

Run the master on a Linux VPS as root — the installer sets up Docker if it's missing. The guided walkthrough (prompts, DNS, admin account, first deploy) lives at **[l8bin.com/quickstart](https://l8bin.com/quickstart)**.

The install ends with a one-time **setup link**: open it to create your admin account with your own username and password. The dashboard's first-run form asks for that setup code, so nobody who merely finds the URL can claim your server. At a terminal the installer also offers to create the account for you (`admin` with a generated password), so you can skip the browser.

**Unattended?** Flags make the install non-interactive — pass your own domain, or `--auto-domain` for the `<ip>.sslip.io` tryout:

```bash
curl -fsSL https://l8b.in | sudo bash -s master --domain example.com
curl -fsSL https://l8b.in | sudo bash -s master --auto-domain
```

The last line is still the setup link, so an agent can install the server for you and hand you that one link: you set the admin password and approve the agent's access in the same browser visit. `--create-admin` creates the `admin` account with a generated password, but only when the output is a terminal — with captured output (an agent, CI, a log) it is skipped, since a password never goes into captured output.

## Deploying Apps

- **CLI** — `l8b ship` builds on your machine and streams the image to the server. No registry needed; Dockerfile optional (Railpack auto-detects). ([CLI reference](docs/reference/cli.md))
- **Dashboard** — click Deploy and enter any public-registry image, or upload a `docker-compose.yml` for multi-service apps.
- **GitHub** — the dashboard's GitHub App writes the workflow + secrets into your repo ([github-connect](docs/topics/github-connect.md)), or wire [l8bin-action](https://github.com/mtsandeep/l8bin-action) by hand.
- **AI agents** — give Cursor or Claude the LiteBin MCP server and let them deploy, verify, and fix end-to-end: [l8bin.com/agents](https://l8bin.com/agents).

Idle apps sleep to zero and wake on the first request; any project can be pinned always-on.

## Architecture

```
┌──────────────┐     ┌───────────────┐     ┌────────────────┐
│  Dashboard   │     │  Orchestrator │     │  Agent (opt.)  │
│  (React)     │     │  (Rust)       │     │  (Rust)        │
│  nginx:alpine│     │  API + Docker │     │  Docker mTLS   │
└──────┬───────┘     └──────┬────────┘     └───────┬────────┘
       │                    │                      │
       └────────────────────┼──────────────────────┘
                            │
                     ┌──────┴────────┐
                     │    Caddy      │
                     │  Reverse Proxy│
                     │  Auto HTTPS   │
                     └───────────────┘
```

- **Orchestrator** — API server, container lifecycle, route management, compose parsing, volume scoping, auth, heartbeat, janitor (Rust, axum)
- **Dashboard** — React UI for deploying apps, managing nodes, configuring settings, and managing services and volumes
- **Caddy** — reverse proxy with automatic TLS termination, dynamic routing via admin API, and custom route proxy support (path-based and subdomain alias)
- **Agent** — runs on remote servers, manages containers locally, handles wake requests autonomously via mTLS

See [Architecture](docs/architecture/architecture.md) for the detailed component breakdown, routing modes, and links to all technical docs.

## Multi-Node (Optional)

Mix any servers, any providers — each agent hosts its own set of apps:

```bash
# On the master — generates mTLS certs, prints a cert bundle
curl -fsSL https://l8b.in | bash -s certs

# On each agent — prompts for the cert bundle
curl -fsSL https://l8b.in | bash -s agent
```

Or start from the dashboard — **Nodes → Add Node** — which walks you through it. Details in [Multi-Server Setup](docs/topics/multi-server.md).

## Documentation

Full documentation lives at **[l8bin.com/docs](https://l8bin.com/docs)** and is always current.

| Core | Link |
|---|---|
| Quick start | [l8bin.com/quickstart](https://l8bin.com/quickstart) |
| Architecture | [docs/architecture/architecture.md](docs/architecture/architecture.md) |
| Design decisions | [docs/architecture/decisions.md](docs/architecture/decisions.md) |
| The `ship` flow (interactive deploy) | [docs/topics/ship.md](docs/topics/ship.md) |
| FAQ / troubleshooting | [docs/topics/faq.md](docs/topics/faq.md) |
| CLI reference | [docs/reference/cli.md](docs/reference/cli.md) |
| REST API | [API docs](https://l8bin.com/docs) · [openapi.json](https://l8bin.com/docs/openapi.json) |
| llms.txt (for agents) | [l8bin.com/llms.txt](https://l8bin.com/llms.txt) · [l8bin.com/llms-full.txt](https://l8bin.com/llms-full.txt) (with API spec) |

## Development

Requires Rust, Docker, and optionally Node.js + pnpm (for the dashboard).

```bash
# Build all
cargo build --release

# Check compilation (fast, no binary)
cargo check

# Start full stack
docker compose --profile master up -d --build
```

The first run has no admin account. The orchestrator logs a one-time setup code (`docker compose logs orchestrator | grep "first-run setup"`) that the dashboard's create-admin form asks for.

On Windows with Docker Desktop, the installer script runs the full stack locally:

```powershell
iex (irm https://l8b.in/windows.ps1)   # add -Clean to tear it down

# Non-interactive, with an admin account printed at the end (only on a real console)
iex "& { $(irm https://l8b.in/windows.ps1) } -CreateAdmin"
```

Caddy generates a self-signed cert for `*.localhost` — expect a browser warning.

See the [Development Guide](docs/dev/development.md) for build scripts, local testing, Windows development, and cross-compilation.
