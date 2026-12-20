# LiteBin

**Self-hosted app deployment platform for one or more VPSes.**

Deploy apps from your laptop or CI, get automatic HTTPS, and let idle apps sleep when nobody is using them. Built to run on a $5–10/mo VPS.

**[Website](https://l8bin.com) · [Quickstart](https://l8bin.com/quickstart) · [Documentation](https://l8bin.com/docs)**

## Install with the installer (recommended)

Master server (orchestrator + dashboard + Caddy):

```bash
curl -fsSL https://l8b.in | bash -s master
```

Agent node:

```bash
curl -fsSL https://l8b.in | bash -s agent
```

Pin a specific release:

```bash
curl -fsSL https://l8b.in | L8B_VERSION=v0.5.0 bash -s master
```

## Manual install with Docker Compose

These images are the server components used by LiteBin. To run the stack without the installer, you need a Linux host with Docker Compose v2, ports `80`/`443` open, and `*.your-domain.com` pointing at the server.

```bash
mkdir -p litebin/{projects,exports,imports}
cd litebin
curl -fsSLO https://github.com/mtsandeep/l8bin/releases/latest/download/docker-compose.yml
curl -fsSLO https://github.com/mtsandeep/l8bin/releases/latest/download/Caddyfile
curl -fsSLO https://github.com/mtsandeep/l8bin/releases/latest/download/env.example
cp env.example .env
```

Set `DOMAIN=your-domain.com` in `.env` (or leave `DOMAIN=localhost` to try it at `https://l8bin.localhost`), then start:

```bash
docker compose pull
docker compose up -d
```

Open `https://<DASHBOARD_SUBDOMAIN>.<DOMAIN>` (default `https://l8bin.your-domain.com`). On first run, create the admin user with the setup code:

```bash
docker compose logs orchestrator | grep -i "setup code"
# If no code is printed:
docker compose exec orchestrator /app/litebin-orchestrator setup-code
```

To upgrade, change `L8B_VERSION` in `.env`, then run:

```bash
docker compose pull && docker compose up -d
```

The manual Compose path does not configure DNS or the host firewall — see the [quickstart](https://l8bin.com/quickstart) for wildcard DNS and VPS setup.

## Image tags

All components are in this one repository:

| Tag | Component |
|---|---|
| `<version>-orchestrator` | Master server: API, deploy engine, scheduler, backup/export, dashboard backend |
| `<version>-agent` | Node agent that runs workloads and reports to the master |
| `<version>-dashboard` | Dashboard UI served by nginx |

All images support `linux/amd64` and `linux/arm64`. Tags are pinned to the matching LiteBin release version; there is no mutable `latest` tag.

Releases older than `v0.5.0` are not published here. Use that release's installer instead:

```bash
curl -fsSL https://l8b.in/v0.4.43 | L8B_VERSION=v0.4.43 bash -s master
```

## Links

- [LiteBin website](https://l8bin.com)
- [Quickstart](https://l8bin.com/quickstart)
- [Documentation](https://l8bin.com/docs)
- [Source code](https://github.com/mtsandeep/l8bin)
- [Releases and changelog](https://github.com/mtsandeep/l8bin/releases)
- [Issues](https://github.com/mtsandeep/l8bin/issues)

LiteBin is open source. If it is useful to you, a star on [GitHub](https://github.com/mtsandeep/l8bin) helps.
