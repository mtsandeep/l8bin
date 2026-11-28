# Capabilities Test Suite (`test-apps/capabilities-test`)

Compose fixtures for testing all LiteBin capability flows (`raw-ports`, `docker-observe`, `host-network`) across:
- Dashboard Compose deploy (`DeployForm` → `Validate` → `Settings` → `DeployProgressModal` → `ProjectCard` → `Settings → Capabilities`)
- Orchestrator API (`POST /compose/validate`, `POST /deploy/compose`, `POST /projects/{id}/start`, `POST /projects/{id}/capabilities`, `POST /projects/{id}/capabilities/strip-host-ports`)

## Compose Files

1. `docker-compose.raw-ports.yml` — Public `web` (`80`) + non-public `cache` (`16379:6379`) which requests `raw-ports`. Supports "Remove host ports instead".
2. `docker-compose.docker-observe.yml` — Requests `docker-observe` (`/var/run/docker.sock`).
3. `docker-compose.multi.yml` — Requests **both** `raw-ports` (`cache` `16379:6379`) and `docker-observe` (`observer` `/var/run/docker.sock`).
4. `docker-compose.host-network.yml` — Requests `host-network` (`network_mode: host`). **Must be deployed with Background project enabled.**

## Test Cases

### Case A: Partial approve + skip remaining (`docker-compose.multi.yml`)
1. Open **Deploy New App → Docker Compose**, paste `docker-compose.multi.yml`, click **Next**.
2. In **Validate**:
   - Check **Raw host ports** (or **Remove host ports instead**).
   - Leave **Docker observation** unchecked.
   - Verify the skip checkbox says **Skip unapproved capabilities & stage** and explicitly lists `Skips only: Docker observation`.
   - Check it, click **Next**, then **Stage**.
3. Verify `DeployProgressModal` immediately shows **Staged** (no infinite spinner) and lists `docker-observe` as skipped.
4. Close modal → on `ProjectCard`, verify:
   - Status is `Awaiting configuration` (`unconfigured`).
   - Clicking **Start** before granting is blocked with a clear error mentioning `docker-observe`.
   - Open **Settings → Capabilities**: `raw-ports` is Granted (unless stripped), `docker-observe` is Needed. Click **Grant** on `docker-observe`.
   - Click **Start** on `ProjectCard` → project starts and transitions to `Running`.

### Case B: Approve all (`docker-compose.multi.yml`)
1. Check both **Raw host ports** and **Docker observation**.
2. Verify the skip checkbox is replaced by: `All requested capabilities are handled and will be applied on deploy.`
3. Click **Next → Deploy** → project deploys and starts normally.

### Case C: Background project with `host-network` (`docker-compose.host-network.yml`)
1. Toggle **Background project** ON, paste `docker-compose.host-network.yml`, click **Next**.
2. Skip `host-network` to stage, then grant in **Settings → Capabilities**, then **Start**.
