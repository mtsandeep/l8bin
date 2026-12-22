# Same-Host Reachability

How deployed apps reach services hosted on the **same server** through their public URLs. User-facing behaviour is documented in [Platform domains](../topics/domains.md); this is the engineering record.

## The Problem

A deployed app that calls a same-host service through its public URL — e.g. the master API at `https://dash.example.com`, another project at `https://api.example.com`, or a custom domain hosted on the same node — resolves that name to the host's own public IP. Docker drops bridge-sourced packets aimed at the host's published ports (NAT hairpin), so the request times out while the same URL works from the host and from the internet.

The same class of failure breaks app → master, app → app on the same node, custom domains of same-host projects, and same-node app → app on agents in `cloudflare_dns` mode. LiteBin fixes it at the platform level so every deployed app gets it for free, without giving up per-project network isolation.

## Two Mechanisms

### 1. Host aliases (`extra_hosts`)

Every project container gets `extra_hosts` entries (`alias:host-gateway`) mapping `host.docker.internal` — plus, on the master, every platform hostname (apex, dashboard, poke, across current, previous, and staged domains) — to Docker's host gateway (the default bridge gateway, `172.17.0.1` on a default install).

- Applied in `merge_extra_hosts` at the single container-creation funnel (`DockerManager::run_service_container`), so every deploy path gets it: master and agent, single and compose, import, demo clones, crash-recreates.
- **User-declared `extra_hosts` win.** Compose entries come first; LiteBin's are appended and deduplicated by hostname (case-insensitive).
- Skipped for host-network services, where it is meaningless.
- Adoption is lazy: containers pick entries up on their next create (redeploy, recreate, env change). Plain start/wake paths reuse the existing container and keep the baked config. Both states are valid; there is no mass-recreate migration.
- Kill switch: `L8B_DISABLE_HOST_ALIASES=1`.

This alone fixes app → master, with zero new components.

### 2. Split-horizon DNS sidecar (`litebin-dns`)

Host aliases cover fixed names; they cannot enumerate every project's domain into every container without a staleness trap. The sidecar resolves the full set dynamically.

- **One binary, two roles.** Both the orchestrator and agent binaries carry a `dns` subcommand (resolver code in `litebin-common::dns_server`). The sidecar container runs the node's own image with `command: dns` — no extra image, no registry pull (a locally-built image name would 404 on pull).
- **Orchestrator-managed.** The master creates and reconciles the sidecar through the same `ensure_sidecar_container` path as the Litestream sidecar, extended with port publishing, per-sidecar caps, create-time env, and drift-recreate (image id, command, env, ports, labels, memory). Toggled from **Settings → General → Routing & DNS** (`split_dns_enabled`); the bearer token and bind IP are generated at first enable, with the bind IP detected through the Docker API. No installer or `.env` involvement.
- **Compose-project isolation.** All sidecars run under the `litebin-sidecars` compose project, so `docker compose down` / `--remove-orphans` in the install directory never removes them.
- **Agents.** The master's first zone push bootstraps an agent's own sidecar (the relay ensures it; the token persists in the agent's data directory). `L8B_DISABLE_SPLIT_DNS=1` is the agent-side opt-out; the master ignores it.
- **Listen and push.** UDP + TCP `:53` on the bind IP. Zone push over HTTP `:5380` (unpublished, host's `litebin-network` only, bearer token): `GET /health`, `POST /load` with a full snapshot (204 when the hash is unchanged). Per-node zones ride the existing mTLS agent API via `POST /internal/dns-zone`, which relays to the agent's local sidecar.
- **Push sites:** boot, piggybacked on every Caddy route sync, custom-domain change, domain-job persist, and the janitor reconcile.
- **Persistence.** The zone lives in a named volume, so agent resolution keeps working when the master is down — the agents-survive-master property is preserved.
- **Default: off.** Flipping the default on is gated on the VPS verification runbook (see [self-hosted-dns.md](../planning/self-hosted-dns.md)).

## Zone Design

| Decision | Choice |
|---|---|
| Zone source | `desired_dns_records()` (`orchestrator/src/cloudflare_router/dns.rs`) computes the full name → IP set: project subdomains, dashboard, poke, custom domains + `www`, alias hosts, demo hosts. `desired_internal_zone()` (`orchestrator/src/dns_sidecar.rs`) turns it into the node's zone. |
| Mode-aware zones | `master_proxy`: the master holds a wildcard for the platform domain (plus previous-domain grace, apex, custom domains); agents hold an empty, forward-only zone. `cloudflare_dns`: each node gets **exact names only** for the projects it hosts (plus its custom domains and alias hosts; dashboard / poke / apex only on the master). A name in the wrong node's zone would black-hole at a Caddy that does not route it. |
| Wildcard match | Equal to, or ends with, `.entry` — so `evil{l8bin.com}` does not match `l8bin.com`. |
| AAAA | Answered with an empty NOERROR. Forwarding would hairpin via the public AAAA on IPv6-enabled installs. |
| CDN/WAF in front | A custom domain enters the zone only if its public resolution points at this host's IP — the same "LiteBin-owned IPs" idea the Cloudflare sync uses. CDN-fronted names stay external automatically. The janitor re-checks, so a domain later moved behind a CDN drops out. |
| Injection | `dns:` is set only when the sidecar is both configured **and** healthy; the list is `[bind IP, upstreams…]` with `options timeout:1 attempts:1`, bounding a sidecar restart stall to about a second. A dead resolver is never injected. |
| Reserved port | 53 joins `litebin_reserved_host_ports()`; a user `0.0.0.0:53` raw-port publish would shadow the bridge bind. systemd-resolved's `127.0.0.53` does not conflict with a bridge-IP bind. |
| Degradation | Sidecar down → `dns:` injection stops; already-created containers fall through to the upstream entries; the host aliases still work. |

Rejected alternatives: attaching projects to `litebin-network` (isolation loss, does not help public-URL configs); enumerating all project domains into every `/etc/hosts` (staleness trap); dnsmasq as a separate image (image drift); a resolver inside the orchestrator process (crash and update coupling).

## Accepted Limitations

- **ufw hosts need a rule.** Container → host IP → published 443 is dropped when ufw is active: Docker excludes same-bridge traffic from the port DNAT, so the packet lands in the host `INPUT` chain. `configure_ufw` in `install.sh` (all roles) allows the RFC 1918 ranges to host ports 80/443 — covering Docker's default pools (including the `192.168` spillover after ~15 networks) and custom pools. Reaching other host ports needs its own rule.
- **Docker Desktop cannot host the sidecar.** Desktop publishes ports through the host-OS proxy, where the bridge IP does not exist, so the publish fails to bind and the toggle shows the bind error. Split DNS is Linux-host-only; host aliases work on Desktop.
- **`docker compose down` takes the sidecar with the stack** (same window as Caddy). Recreate-on-drift replaces the container; zone data persists in the volume.
- **Rootless Docker** auto-disables split DNS on that host.
- Compose `dns:` is not reconciled (declared ignored in the compat table).
- A domain under a CDN has no "force internal path" option — its public URL does not resolve internally without split DNS either, so nothing is lost.

## Memory

The host aliases add nothing. The resolver adds about 2 MB to each binary (hickory) and roughly 8–15 MB RSS per host with the sidecar enabled, plus ~60 bytes of `resolv.conf` per container. See [memory-footprint.md](../dev/memory-footprint.md).

## Implementation Map

| Piece | Location |
|---|---|
| Host-alias merge and injection | `litebin-common/src/docker/container/run.rs` |
| Platform hostname list | `orchestrator/src/platform.rs` |
| Resolver (`dns` subcommand), zone matching, HTTP push | `litebin-common/src/dns_server/{mod,zone,http}.rs` |
| Sidecar lifecycle, zone builder, health gate, push sites | `orchestrator/src/dns_sidecar.rs` |
| Zone relay to an agent | `orchestrator/src/nodes/client.rs`, `agent/src/routes/dns_zone.rs` |
| Record set | `orchestrator/src/cloudflare_router/dns.rs` |
| Toggle and setting | `orchestrator/src/routes/global_settings/split_dns.rs`, `dashboard/src/components/settings/GeneralPanel.tsx` |
| Sidecar primitive shared with platform backup | `litebin-common/src/docker/container/sidecar.rs` |

## Test Plan

- **Unit:** `merge_extra_hosts` semantics (user wins, dedup, case-insensitive, None + empty → None); `host_alias_list` covers previous and staged domains; zone matching (wildcard hit/miss, suffix-not-substring, per-node zones exclude cross-node names); `ZoneSpec` serde round-trip; `/load` 200 / 204 / 401 / 400; A synthesis and AAAA empty NOERROR; `desired_internal_zone` (wildcards, enumerated customs + `www`, background projects excluded, CDN-proxied excluded, grey-cloud included); health gate (unhealthy → no `host.dns`).
- **Live `#[ignore]`:** forwarder against a real resolver.
- **Local (Docker Desktop):** host-alias checks in `/etc/hosts`.
- **VPS (user-run):** the runbook in [self-hosted-dns.md](../planning/self-hosted-dns.md).
