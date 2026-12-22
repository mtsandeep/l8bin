---
status: partially-shipped
---
# IPv6 / IPv6-only Support

First-class IPv6 support across three tiers: (1) correct behavior on any host where Docker IPv6 is enabled, (2) installable on IPv6-only VPSes (the cheapest tier: Vultr $2.50, Hetzner v6-only, free tiers), (3) IPv6 nodes + AAAA routing in multi-server. No competing self-hosting PaaS (Coolify, Dokploy, CapRover) supports IPv6-only today — the ecosystem answer is "add an IPv4" ([representative thread](https://community.n8n.io/t/self-hosted-n8n-on-coolify-in-a-hetzner-vps-cant-connect-to-google-services/83245/9)).

---

## Case study that drove this (Vultr t1)

IPv6-only VPS, full install required five manual host fixes:

| Layer | Symptom | Manual fix applied |
|---|---|---|
| Host DNS | GitHub/Docker Hub unreachable (no AAAA, host resolver has no DNS64) | `/etc/resolv.conf` → nat64.net public DNS64 + `chattr +i` |
| Docker daemon | `apt-get` fails in image builds (default bridge is IPv4-only) | `daemon.json` `{ipv6, fixed-cidr-v6}` |
| Compose network | Caddy can't reach Let's Encrypt, orchestrator can't reach caddy admin | `enable_ipv6: true` on `litebin-network` |
| Installer IP detection | Tryout domain built from the **NAT64 gateway's** IPv4 (`159-69-108-193.sslip.io`) | `set-domain` + `.env` to dashed-IPv6 sslip host |
| Dashboard proxy | 502s — nginx binds `0.0.0.0:80`, orchestrator dials AAAA-first with no fallback | patched `nginx.conf` `listen [::]:80;` (local only) |

Final state works; the nginx patch and compose/network/daemon tweaks are all clobbered by the next installer update (see the installer bullet under *What is still open*). t1 remains as the test rig for this track.

Key runtime discovery: on IPv6-enabled Docker networks, names resolve **AAAA-first**; our Rust clients dial the AAAA and do **not** fall back to A, while most listeners bind IPv4-only. That mismatch — not anything IPv6-specific — is the root defect class for M1.

---

## What shipped in M1a

- **Address-family fallback for every internal HTTP client.** `litebin-common/src/net.rs` holds an IPv4-first resolver and a shared `client_builder()`. On an IPv6-enabled Docker network names resolve AAAA-first and stock reqwest does not fall back to A; the resolver merges both families so a refused one falls through to the other. It is wired into the orchestrator and agent `proxy_client`s, the Caddy admin client, and the per-node agent clients — including `resolve_node_addr`. **New clients must use `client_builder()`, not `reqwest::Client::new()`.**
- **Dual-stack binds.** `HOST` defaults to `[::]`, the agent's listeners use `wildcard_addr()` (dual-stack, falling back to `0.0.0.0` when the kernel has no IPv6), and the dashboard nginx listens on `[::]:80` as well as `:80`. The Caddy admin listener was already dual-stack.
- **Readiness accepts either family.** `wait_for_network_ready` takes `GlobalIPv6Address` as well as the IPv4 address.
- **FAQ host-prep guide** for IPv6-only VPSes ([faq.md](../topics/faq.md)).

The IPv6-only VPS (t1) acceptance run is folded into M2 below.

## What is still open

Grouped by layer; each item is picked up by a milestone below.

- **Address formatting — no bracket helpers.** `format!("{}:{}", host, port)` and `host.split(':').next()` sites still assume IPv4: `agent_base_url` and the remote upstream dials (`orchestrator/src/nodes/client.rs`, `routing_helpers.rs`), direct-upload base URLs (`routes/images.rs`, `cli/src/upload.rs`), the agent-caddy ask endpoint, Host-header port stripping in the wakers and heartbeat code, registry host parsing, and `localhost` special cases with no `::1`. The GitHub webhook reachability scan is IPv4-literal-only.
- **Public-IP detection is IPv4-only.** `detect_public_ip()` queries IPv4-only providers, so `public_ip` stays empty on an IPv6-only host — DNS sync is skipped and direct upload is disabled. Escape hatches today: `PUBLIC_IP` / `AGENT_PUBLIC_IP`, the `dns_target` setting, manual `set-domain`.
- **The DNS layer is A-only.** Record type `"A"` is hard-coded in the Cloudflare sync and the domain job; the `dns_records` ledger has no record-type column; preflight string-compares against an IPv4-only expected value. Orange-cloud proxied records work in front of Caddy's on-demand TLS, so `proxied` is a plumbing question, not a design risk.
- **Docker IPv6 is never configured.** Network creation passes no `EnableIPv6` / IPAM; `DOCKER_HOST` injections and loopback dials use `127.0.0.1`; raw-port publishes bind `0.0.0.0` only. Intra-node addressing itself is sound — deterministic container names plus Docker DNS aliases, never container IPs.
- **Installer.** No `daemon.json` handling, no `enable_ipv6` emission, DNS hints print A records only, the tryout sslip transform assumes IPv4 (and on NAT64 hosts captures the gateway's IPv4), and the update flow regenerates compose / Caddyfile / nginx in ways that clobber manual IPv6 fixes.


## Design decisions

| # | Decision | Recommendation |
|---|---|---|
| D1 | Client family-fallback strategy — **done (M1a)** | One shared client-builder helper in `litebin-common` with a custom resolver that orders/merges A+AAAA so a refused family falls through to the other. Stock reqwest does **not** fall back. Every new client goes through it. |
| D2 | Bind strategy — **done (M1a)** | Dual-stack everywhere: `HOST` default `[::]`, agent listeners via `wildcard_addr()`, nginx `listen [::]:80;`. The Caddy admin listener was already dual-stack. |
| D3 | Address formatting | Small helpers in `litebin-common`: `format_host_port(host, port)` (brackets when host parses as IPv6) + `split_host_port` / Host-header parser (bracket-aware). Replace every site listed under "still open". Envelope: accept and canonicalize IPv6-literal `nodes.host`. |
| D4 | Public-IP detection | `detect_public_ip()` returns `IpAddr`: add `api64.ipify.org` / `ipv6.icanhazip.com`, keep v4 preference on dual-stack (A-record ecosystem), accept v6 when it's all there is. Installer mirrors; sslip transform handles both forms (dashed v6). |
| D5 | DNS record family | Type follows the node's `public_ip` family: A for v4, AAAA for v6; both records when both known. Add `record_type` to the ledger + list/upsert paths. `proxied` becomes a routing setting (default off; required on for IPv6-only nodes to serve IPv4 visitors via Cloudflare). Preflight compares family-correctly. |
| D6 | Docker IPv6 networks | Conditional: only emit `enable_ipv6` / `EnableIPv6` when the host is IPv6-only (or user opts in). With M1a's family fallback in place, enabling v6 does not break waker/probe dials to v4-only containers. IPv6-only hosts must get it; dual-stack hosts should not silently change behavior. |
| D7 | Update-flow preservation | Compose regen preserves an existing `enable_ipv6` key; Caddyfile regen diff-prompts like compose instead of silent overwrite (general fix, IPv6 is just the first casualty). The nginx `[::]` listen is part of M1a. |
| D8 | Readiness gating — **IP field done (M1a)** | `wait_for_network_ready` accepts either `ip_address` or `GlobalIPv6Address`. Still open: loopback dials (`127.0.0.1` → `localhost` or `[::1]` alternative) go through the D3 helper. |

---

## Milestones

Claim ladder: **M1a** → "IPv6-only hosts supported (with documented host prep)" · **M2+M3** → "IPv6-only hosts fully supported" (zero manual steps; residual limits are inherent to the box, see test plan).

### M1a — Minimal: IPv6-only works with documented host prep — SHIPPED

The smallest code set that makes the five host-prep steps below sufficient — without it, no host prep is enough: the 502s came from code behavior, not host config. See [What shipped in M1a](#what-shipped-in-m1a).

Host prep the FAQ entry documents (user-side, permanent characteristics of an IPv4-less box):

1. `resolv.conf` → DNS64 resolvers + `chattr +i` — outbound egress to IPv4-only endpoints (GitHub, Docker Hub, registries)
2. `/etc/docker/daemon.json` `{ipv6, fixed-cidr-v6}` + daemon restart — image builds
3. `enable_ipv6: true` on `litebin-network` + `docker compose up -d` — container egress; **re-add after every litebin update** until M2's D7
4. Domain entered manually at install (real domain, or dashed-IPv6 sslip host) — skips the tryout auto-detect NAT64-IP trap
5. Cloudflare AAAA + orange, routing mode `master_proxy` — how IPv4 visitors reach the box

**Done when:** a t1-class box, following only the FAQ host prep, installs and passes the feature checklist (deploy → wake → sleep → serve on dashed-v6 sslip and on a CF-proxied domain). No regression on IPv4-only (CI + local stack).

### M1b — Remaining sweep (dual-stack parity, no host-prep dependency)

1. D3 bracket helpers + replace every formatting/Host-parsing site listed under *still open* (IPv6-literal `nodes.host`, Host headers, registry hosts, upload URLs).
2. Remaining clients through the D1 builder: registries ad-hoc client, capabilities self-test, agent activity/wake-report reporters.
3. `::1` localhost special-cases; dev-mode `http://localhost:{port}` report URLs against the now-`[::]`-bound orchestrator.
4. Raw-port publishes dual-stack ([run.rs](../../litebin-common/src/docker/container/run.rs) `host_ip: Some("0.0.0.0")` sites).
5. Loopback-family cleanup for DOCKER_HOST injections and `is_port_ready`.
6. GitHub manifest IPv6-sslip reachability scan (else defer to M4).

**Done when:** the same dual-stack host with `enable_ipv6` hand-applied passes the checklist including IPv6-literal `nodes.host` and raw ports; no site from the client list or the address-formatting bullet remains unconverted.

### M2 — IPv6-only master install

1. D4 detection (installer + runtime + sslip dashed-v6 transform).
2. D6 conditional daemon.json/compose/agent-network IPv6 emission + D7 preservation.
3. Installer DNS hints: AAAA when v6-only; NAT64/DNS64 hint when GitHub unreachable and host is v6-only.
4. FAQ "IPv6-only VPS" entry extended with installer-automation notes (the entry itself ships with M1a).

**Done when:** the full t1 sequence is a zero-manual-step `install.sh` run on a fresh IPv6-only VPS.

### M3 — IPv6 nodes & Cloudflare AAAA

1. D5 record-family support end-to-end (ledger type, list/upsert, cleanup, token proof).
2. `proxied` routing setting (orange-cloud mode) + docs (Full-strict SSL mode note).
3. Preflight family-aware comparison.
4. Multi-server docs: IPv6-only agents, `nodes.host` as v6 literal (bracket-safe through D3).

**Done when:** an IPv6-only agent registers to an IPv6-only master over public DNS; project domains get AAAA records; proxied records serve IPv4 visitors.

### M4 — optional polish

- IPv6-literal `nodes.host` everywhere (upload URLs, remote dials) verified e2e.
- 464XLAT/`clatd` note in docs for literal-IPv4 edge cases on IPv6-only hosts.
- GitHub webhook reachability scan learns IPv6 sslip hosts.

---

## Test plan

- **t1 (Vultr IPv6-only)** — permanent rig; M1a acceptance target (FAQ host prep only), then M2 e2e: reinstall from scratch, sslip tryout domain auto-correct, deploy → wake → sleep → wake, custom domain with Cloudflare AAAA + orange.
- **Dual-stack rig** — any existing dev VPS + hand-applied `enable_ipv6` for M1a/M1b (this is also the config real users hit when they enable IPv6 themselves — the primary regression surface).
- **IPv4-only** — local stack + CI: zero behavior change guard.
- Per-milestone checklists: deploy single-service + compose apps whose containers bind `0.0.0.0`, `:80`-style wildcard binds, and `[::]` binds; wake-from-sleep; transfers/export-import; registries pull; direct upload; GitHub connect webhook.

## Docs to touch

- FAQ IPv6-only entry is live (shipped with M1a). Remaining: `multi-server.md` AAAA/IPv6-agent section (M3), `configuration.md` `PUBLIC_IP`/`dns_target` family notes, installer hint strings, this doc's status line per milestone.
