# Import demo stacks

Four foreign workloads for testing LiteBin's **Scan & Import** locally. The litebin stack (orchestrator + dashboard + caddy) should already be running. Start these, scan in the dashboard (`/manage/import`), and each one exercises a different import path:

| Stack | Kind | What it tests |
|---|---|---|
| `demo-single` | plain `docker run` (no compose labels) | standalone-container import; converted to a Compose project with a reconstructed compose.yaml |
| `demo-multi` | 3-service compose (`web`+`api`+`db`) | multi-service grouping, `depends_on: service_healthy`, named volume `pgdata` (adopted-volumes must survive recreates), relative bind `./site` (rewritten to absolute) |
| `demo-socket` | 1-service compose mounting `/var/run/docker.sock` | **recreate consent**: "needs confirmation" chip → Enable import → service recreated sanitized (`DOCKER_HOST` → read-only proxy, `docker-observe` granted); no undo for this group |
| `demo-rawports` | 1-service compose with `8103:80` | raw-ports capability: review shows the toggle / preview reports the requirement |

## Start

```bash
# 1. standalone container (docker run)
bash test-apps/import-demo/single/run.sh

# 2-4. compose stacks (distinct project names => distinct scan groups)
docker compose -p demo-multi    -f test-apps/import-demo/multi/compose.yaml    up -d
docker compose -p demo-socket   -f test-apps/import-demo/socket/compose.yaml   up -d
docker compose -p demo-rawports -f test-apps/import-demo/rawports/compose.yaml up -d
```

Verify before importing:

```bash
curl http://localhost:8101   # demo-single works
curl http://localhost:8102   # demo-multi web page
curl http://localhost:8103   # demo-rawports nginx
docker logs $(docker ps -qf name=docker-watch)   # socket app: lists containers every 10s
```

## What to look for when importing

- **demo-single / demo-multi**: adopted live (renamed `litebin-<id>[.<service>]`, never stopped); `demo-multi`'s stored compose gains `x-litebin: adopted-volumes: [demo-multi_pgdata]` — after a **Recreate**, the postgres data is still there and the project delete leaves the volume alone.
- **demo-socket**: card shows the amber *needs confirmation* chip (click it to expand); inside, the reasons box lists `docker-watch` — *Enable import* recreates it. Afterwards `docker logs` shows `docker ps` still working through the proxy; the group is marked not-undoable in Previous imports.
- **demo-rawports**: either grant *Allow raw ports* (8103 keeps working) or strip it (subdomain-only ingress).

## Cleanup (removes them even after import — use the dashboard delete for imported ones)

```bash
docker rm -f demo-single
docker compose -p demo-multi    -f test-apps/import-demo/multi/compose.yaml    down -v
docker compose -p demo-socket   -f test-apps/import-demo/socket/compose.yaml   down
docker compose -p demo-rawports -f test-apps/import-demo/rawports/compose.yaml down
```
