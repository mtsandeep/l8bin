---
status: not-started
---
# Same-Host Reachability: Open Items

Host aliases and the split-horizon DNS sidecar have shipped — see [same-host-reachability.md](../architecture/same-host-reachability.md) for how they work and [domains.md](../topics/domains.md) for the user-facing behaviour. This plan covers the two things still open.

## 1. Flip split DNS on by default

Split DNS (`split_dns_enabled`) is **off by default** today. Before it becomes the default, the runbook below has to pass on a real VPS — Docker Desktop cannot host the sidecar, so that is the only place to run it.

### VPS verification runbook (gates the default-on flip)

On a rootful Linux Docker host, in order:

```bash
# 0. Sanity check — BEFORE enabling anything. If this fails, the
#    gateway → published-port path is broken on this host: stop and
#    investigate the host firewall before going further.
docker exec <app-container> sh -c \
  "echo '172.17.0.1 dash.<domain>' >> /etc/hosts && wget -qO- --no-check-certificate -T 5 https://dash.<domain>/ && echo REACH-OK"

# 1. Host aliases (always on). Redeploy any app from the dashboard, then:
docker exec <app-container> grep host-gateway /etc/hosts        # host.docker.internal + dash.<domain> lines
docker exec <app-container> wget -qO- --no-check-certificate -T 5 https://dash.<domain>/health && echo ALIASES-OK

# 2. Enable split DNS — Dashboard → Settings → General → Routing & DNS →
#    "Same-host reachability (split DNS)". Wait for the status line to turn
#    healthy (it shows the bind IP), then:
docker ps --filter name=litebin-dns                        # orchestrator-managed sidecar running
# 3. Redeploy an app, then:
docker exec <app-container> cat /etc/resolv.conf                # nameserver <bind ip> + fallback; options timeout:1 attempts:1
docker exec <app-container> nslookup dash.<domain> <bind-ip>     # → the gateway IP
docker exec <app-container> nslookup github.com <bind-ip>        # → real answer (forwarding)
docker exec <app-container> wget -qO- --no-check-certificate -T 5 https://dash.<domain>/ && echo SPLIT-DNS-OK
dig @1.1.1.1 dash.<domain> +short                             # external DNS unchanged (public IP)

# 4. Resilience + guards:
docker restart litebin-dns && docker exec <app-container> nslookup github.com <bind-ip>   # still resolves (fallback)
docker inspect litebin-dns --format '{{index .Config.Labels "com.docker.compose.project"}}'  # litebin-sidecars
docker logs litebin-dns --tail 5                                # /load 200s, health
# raw port 53 deploy attempt → refused with the reserved-port warning

# 5. Agent node (cloudflare_dns installs): the same sanity check against the agent's
#    own public name first, then confirm the agent resolv.conf, same-node
#    app→app via public URL, zone persistence across an agent-dns restart,
#    and resolution surviving a master outage.
```

**Done when:** steps 1–4 pass on the master and step 5 on an agent in `cloudflare_dns` mode, with no regression on an IPv4-only install.

## 2. Self-hosted authoritative DNS (scoping only)

Direct-to-node routing without the Cloudflare dependency. It needs LiteBin to run its own DNS server; the split-DNS sidecar is that server.

- `desired_dns_records()` (`orchestrator/src/cloudflare_router/dns.rs`) is already provider-agnostic; `RoutingProvider::sync_dns_only` is the seam for a `SelfHostedDnsRouter`, a sibling of `CloudflareDnsRouter`.
- The sidecar serves the zone authoritatively on public port 53 (`ufw allow 53`); today it listens on the bridge IP only.
- Installer prompts for NS delegation (glue records, AXFR ACL).
- Agents act as zone secondaries (hickory AXFR).

Not scheduled. Take up when someone actually needs DNS without Cloudflare.
