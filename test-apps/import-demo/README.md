# Import demo stacks

Eight foreign workloads for testing LiteBin's **Scan & Import** locally. The litebin stack (orchestrator + dashboard + caddy) should already be running. Start these, scan in the dashboard (`/manage/import`), and each one exercises a different import path:

| Stack | Kind | What it tests |
|---|---|---|
| `demo-single` | plain `docker run` (no compose labels) | standalone-container import; converted to a Compose project with a reconstructed compose.yaml |
| `demo-flags` | `docker run` with typical user flags (env, labels, volume, restart) | reconstructed compose carries **only user-set values**: new env `DEMO_FLAG` and image-var override `NGINX_VERSION` are kept, image-provided env (`PATH`, `NJS_VERSION`…), the image's `maintainer` label, its default ENTRYPOINT/CMD and docker's injected `HOSTNAME` are stripped; user labels `demo.flags` + `maintainer` override, port 8107, volume `demo-flags-data` and `restart: unless-stopped` are kept |
| `demo-multi` | 3-service compose (`web`+`api`+`db`) | multi-service grouping, `depends_on: service_healthy`, named volume `pgdata` (adopted-volumes must survive recreates), relative bind `./site` (rewritten to absolute) |
| `demo-socket` | 1-service compose mounting `/var/run/docker.sock` | **recreate consent**: "needs confirmation" chip → Enable import → service recreated sanitized (`DOCKER_HOST` → read-only proxy, `docker-observe` granted); no undo for this group |
| `demo-rawports` | 1-service compose with `8103:80` | raw-ports capability: review shows the toggle / preview reports the requirement |
| `demo-complex` | 5-service compose (`proxy`+`api`+`worker`+`db`+`cache`) | richer **live-adopt** (no recreate): 2 bridge networks (`frontend`/`backend`), 3 named volumes (short-form `pgdata`/`redisdata` + long-form `worker_state`), 2 relative binds (short-form `./site` + long-form `./config/nginx.conf`), `env_file` + `${VAR}` interpolation, `service_healthy` chain, `expose`, `tmpfs`, `logging`, `stop_grace_period`, `labels` |
| `demo-caddy` | 2-service compose (`proxy` Caddy + `backend`) | nested Caddy reverse proxy (`auto_https off`): `/compressed` tests inner `zstd`/`gzip` passthrough, `/raw` tests outer LiteBin compression, response echoes `X-Forwarded-*` headers |
| `demo-traefik` | 2-service compose (`traefik` + `backend`) | nested Traefik v3 reverse proxy via file provider (no `docker.sock`, live-adopt): `/compressed` tests inner `compress` middleware passthrough, `/raw` tests outer LiteBin compression, response echoes `X-Forwarded-*` headers |

## Start

```bash
# Idempotent: only creates/starts missing or stopped stacks
bash up.sh

# Run demo-socket as a standalone `docker run` container instead of compose
bash up.sh --socket-run
```

Re-run the same command anytime after removing one or more stacks — existing running containers are left alone and only the missing ones are brought back up.

Verify before importing:

```bash
curl http://localhost:8101   # demo-single works
curl http://localhost:8107   # demo-flags works
curl http://localhost:8102   # demo-multi web page
curl http://localhost:8103   # demo-rawports nginx
curl http://localhost:8104   # demo-complex proxy page
curl http://localhost:8104/api   # demo-complex proxy -> api JSON
curl -i -H "Accept-Encoding: gzip, zstd" http://localhost:8105/compressed   # demo-caddy (inner compressed)
curl -i -H "Accept-Encoding: gzip, zstd" http://localhost:8106/compressed   # demo-traefik (inner compressed)
docker logs $(docker ps -qf name=docker-watch)   # socket app: lists containers every 10s
```

## What to look for when importing

- **demo-single / demo-multi**: adopted live (renamed `litebin-<id>[.<service>]`, never stopped); `demo-multi`'s stored compose gains `x-litebin: adopted-volumes: [demo-multi_pgdata]` — after a **Recreate**, the postgres data is still there and the project delete leaves the volume alone.
- **demo-flags**: the reconstructed compose should be exactly this (user-set values only — check the resolved compose in the review's preview card):

  ```yaml
  services:
    web:
      image: nginx:alpine
      restart: "unless-stopped"
      labels:
        "demo.flags": "ran"
        "maintainer": "demo"
      environment:
        "NGINX_VERSION": "9.9.9-overridden"
        "DEMO_FLAG": "hello"
      ports:
        - "8107:80/tcp"
      volumes:
        - demo-flags-data:/usr/share/nginx/html
  x-litebin:
    adopted-volumes:
      - demo-flags-data
  ```

  Nothing else: no `PATH`/`NJS_VERSION`/… env (image-provided), no `entrypoint`/`command` (equal to the image's own), no docker-injected `HOSTNAME`. The named volume is referenced by its Docker name and recorded in `x-litebin.adopted-volumes` — like `demo-multi`'s `pgdata`, it mounts verbatim across recreates and survives project delete (not re-scoped to a fresh `litebin_<project>_*` volume).
- **demo-socket**: card shows the amber *needs confirmation* chip (click it to expand); inside, the reasons box lists `docker-watch` — *Enable import* recreates it. Afterwards `docker logs` shows `docker ps` still working through the proxy; the group is marked not-undoable in Previous imports.
- **demo-rawports**: either grant *Allow raw ports* (8103 keeps working) or strip it (subdomain-only ingress).
- **demo-complex**: adopted live (no recreate warning); preview rewrites both short-form (`./site`) and long-form (`./config/nginx.conf`) relative binds to absolute paths, rewrites all 3 named volumes (`demo-complex_pgdata`, `demo-complex_redisdata`, `demo-complex_worker_state`) into `x-litebin: adopted-volumes`, and interpolates `${APP_PORT}` / `${DB_*}` / `${LOG_LEVEL}` from `.env`. After import, verify `/api` still proxies through nginx and `worker`'s `/var/lib/worker/heartbeat.log` survives a recreate.
- **demo-caddy / demo-traefik**: adopted live (neither mounts `docker.sock`). Disable inner TLS (`auto_https off` / HTTP-only entrypoint) because LiteBin's top-level Caddy terminates SSL. After import, test both paths through the LiteBin domain with `curl -i -H "Accept-Encoding: gzip, zstd"`: `/compressed` should return the inner proxy's `Content-Encoding` untouched (no double compression), and `/raw` should be compressed by LiteBin's edge Caddy. The JSON body echoes `X-Forwarded-*` headers received by `backend`.

## Cleanup (removes them even after import — use the dashboard delete for imported ones)

```bash
docker rm -f demo-single demo-flags demo-socket-watch 2>/dev/null || true
docker volume rm demo-flags-data 2>/dev/null || true
docker compose -p demo-multi    -f multi/compose.yaml    down -v
docker compose -p demo-socket   -f socket/compose.yaml   down
docker compose -p demo-rawports -f rawports/compose.yaml down
docker compose -p demo-complex  -f complex/compose.yaml        down -v
docker compose -p demo-caddy    -f nested-caddy/compose.yaml   down
docker compose -p demo-traefik  -f nested-traefik/compose.yaml down
```
