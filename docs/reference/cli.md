# LiteBin CLI (`l8b`)

Deploy apps to your LiteBin server from the terminal.

## Install

```bash
curl -fsSL https://l8b.in | bash -s cli
```

## Authentication

The CLI supports two auth methods:

| Method | Use case | Priority |
|--------|----------|----------|
| Deploy token (`L8B_TOKEN`) | CI/CD, scripts, GitHub Actions | 1st |
| Session cookie (`l8b login`) | Local development, interactive use | 2nd |

### Login

```bash
l8b login --server https://l8bin.example.com
```

Opens a login menu: **device pairing** (default — a short code you approve in the dashboard at `/connect`; the CLI's next poll receives a scoped token) or **username/password** (a session cookie). `--pair` skips the menu and runs pairing directly, so agents and scripts can use it headlessly; `--scope` requests a specific token scope. Credentials are saved under `~/.config/litebin/`.

### Logout

```bash
l8b logout
```

Clears the saved session.

### Deploy token

Set the `L8B_TOKEN` environment variable or use `--token`:

```bash
# Environment variable (recommended for CI/CD)
export L8B_TOKEN=your-token-here
l8b deploy --project myapp --server https://l8bin.example.com --port 3000

# CLI flag
l8b deploy --project myapp --server https://l8bin.example.com --port 3000 --token your-token-here

# Save to config so you don't need to pass it every time
l8b config set --server https://l8bin.example.com --token your-token-here
l8b deploy --project myapp --port 3000
```

Tokens are created from the dashboard under **Settings > Access Tokens**, or auto-generated when using `l8b ship`. Each token carries a cumulative scope: `read` (see state), `deploy` (default — also grants read), `manage` (+ lifecycle, settings, env writes), or `admin` (+ delete, nodes, global settings). Tokens can also be bound to a single project.

## Commands

### `l8b deploy`

Build and deploy the current directory to a LiteBin project.

```bash
l8b deploy --project <PROJECT_ID> [options]
```

Common flags: `--port` (internal app port; omitted, the first `EXPOSE` in the Dockerfile is used — port-less web deploys fail fast instead of guessing), `--path`, `--dockerfile`, `--node` (target node), `--cmd`, `--memory`/`--cpu` (resource limits), `--no-auto-stop`, `--background` (no managed URL, always-on), `--compose`/`--service` (multi-service deploys), `--build` (force building compose services with `build:` even when `image:` is also set), `--pull` (force pulling registry images even when the tag exists on the target node), `--secret` (repeatable, include a specific .env in the build), `--env-file` (extra env file for the build), `--no-env` (exclude build-time env entirely), `--grant-capability` (repeatable: `docker-observe`, `host-network`, `raw-ports`), `--defer-capability` (repeatable; stage without granting — starting stays blocked until the capability is granted), `--strip-host-ports` (rewrite HOST:CONTAINER mappings to container-only so raw-ports isn't needed), and `--upload auto|direct|relay`.

> **Every flag, default, and env-var equivalent** (`--server`/`L8B_SERVER`, `--token`/`L8B_TOKEN`, `--ci`/`L8B_CI`, `--json`/`L8B_JSON`, …) is listed in the [CLI Reference](../reference/cli-reference.md) — regenerated from `l8b --generate-markdown` on every release, so it is always current. This page stays narrative on purpose.

### Build strategy

The CLI auto-detects how to build your app:

1. **Dockerfile found** — builds with `docker build`
2. **No Dockerfile** — builds with [Railpack](https://github.com/railwayapp/railpack) (auto-detects Node.js, Python, Go, Rust, etc.)

### Examples

**Basic deploy** (Node.js app on port 3000):

```bash
l8b deploy --project myapp
```

**Python app on port 8080**:

```bash
l8b deploy --project api --port 8080
```

**Custom Dockerfile**:

```bash
l8b deploy --project myapp --dockerfile Dockerfile.prod
```

**Deploy from a different directory**:

```bash
l8b deploy --project myapp --path ./services/frontend
```

**With resource limits**:

```bash
l8b deploy --project myapp --memory 512 --cpu 1.0
```

**Custom container command**:

```bash
l8b deploy --project myapp --cmd "node server.js --production"
```

**Keep running 24/7** (disable auto-stop):

```bash
l8b deploy --project myapp --no-auto-stop
```

**Background project** (worker, agent, or scheduler with no HTTP endpoint):

```bash
l8b deploy --project my-worker --background
```

The same flag applies to Compose deployments. It explicitly sets the project type; Compose services and ports do not infer it:

```bash
l8b deploy --project my-services --compose --background
```

**Compose deploy** (multi-service with docker-compose.yml):

```bash
# Auto-detected when compose file exists
l8b deploy --project myapp

# Selective service rebuild
l8b deploy --project myapp --service api --service worker

# Force compose mode explicitly
l8b deploy --project myapp --compose
```

### `l8b ship`

The one command that runs everything — deploy new or existing projects, switch destinations, push env, grant capabilities, manage lifecycle, all interactively. Requires a prior `l8b login` session.

New projects explicitly choose **Web app / HTTP API** (the default) or **Background project**. Background projects skip public service and port prompts and have no managed URL.

When the directory's `l8b.toml` names a project, it is offered (and preselected) as the first choice. With [named destinations](../topics/ship.md#where-it-deploys-anchor-and-destinations) configured, ship lists them first; every deploy records the target back into `l8b.toml` (anchor) or the matching destination in `l8b.local.toml`.

Variant stacks (`docker-compose.*.yml`) get a picker — or `--compose <file>` — remembered as the repo's choice. Full walkthrough — destinations, build-time vs runtime env, staging and the resume flow, credential repair: [the `l8b ship` flow](../topics/ship.md).

```bash
l8b ship [options]
```

Flags (`--path`, `--port` to skip the prompt, `--secret`, `--no-env`, `--verbose` to print every build and upload step instead of [one status line per service](../topics/ship.md#build-and-upload-output)): see the [CLI Reference](../reference/cli-reference.md).

#### Flow

```
$ l8b ship
? Deploy to
> my-app (from l8b.toml)
  New project
  Existing project

(first run in a directory — no l8b.toml yet:)
$ l8b ship
? Deploy to
> New project
  Existing project

? Project name: my-app

  :: Creating project my-app...
  ✔ Project created
  🔐 Deploy token generated for my-app. Save it for CI/CD:
  ! L8B_TOKEN=a1b2c3d4...

? App port [3000]:
  🔍 Analyzing project...
  🔍 Detected Node.js (using Dockerfile)
  :: Target platform: linux/amd64
    my-app  ✓ 166.71 MiB · built in 42s · uploaded 58.54 MiB in 30s
  ✔ Deployment staged

  ⏸ Awaiting runtime configuration
     Runtime variables (DB passwords, API keys, etc.) are injected when containers start.
? Runtime env setup
> Push from a local .env — LiteBin writes it for me
  I'll place the .env on the server myself      (shows the node path, waits)
  Skip — this app needs no runtime env

  (after a push the server's env is listed with masked values;
   "Start containers now" is then the default)

  ✔ Deploy successful!

  :: Wrote l8b.toml — future ships default to this project
  🌐 Live at: https://my-app.l8b.in
  ✔ HTTPS ready

  💡 Use this token to redeploy from CI/CD:
     L8B_TOKEN=a1b2c3d4... l8b deploy --project my-app --port 3000
```

The first deploy moves from `pending` (project created, nothing staged) to `unconfigured` (image/compose and `.env` staged), then pauses so you can edit the server-side `projects/<id>/.env` before any containers start. Choose **Start containers now** immediately if no runtime env is needed; this moves the project through `deploying` to `running`. If you pause, the image stays ready without starting; run `l8b ship` again, select the project, and choose **Resume deployment** (no rebuild).

When selecting **Existing project**, a list of projects is shown with their status, image, and port:

```
? Select project
> my-api        Running    nginx:alpine    port 8080
  web-frontend  Stopped    node:20-alpine   port 3000
  docs-site     Pending    —                —
```

#### What `ship` does automatically

1. **Creates the project** (if new) on the server
2. **Generates a deploy token** scoped to the project — displayed so you can save it for CI/CD later
3. **Detects your framework** (Node.js, Python, Go, Rust, Java, Docker) for informational display
4. **Builds and uploads** images
5. **Stages the first deploy** (writes compose/metadata and creates the target-node `.env`) without starting containers
6. **Waits for runtime configuration**, then starts containers after confirmation

For advanced options (custom Dockerfile, resource limits, node selection), use `l8b deploy` with flags. Non-interactive `l8b deploy` / CI paths do not pause for runtime configuration.

## Bootstrap, health, and server admin

```bash
l8b init                # write l8b.toml project defaults (project, node, server);
                        #   --mcp also emits .mcp.json, --agents adds a managed
                        #   "Deploying (LiteBin)" section to AGENTS.md
l8b doctor              # environment sanity checks with recovery hints
l8b setup --server URL  # first-run bootstrap: create the admin account on a fresh server
l8b mcp                 # run a stdio MCP server exposing l8b as tools (coding agents)
l8b status              # CLI status: stored logins, current server, auth identity
```

Domains and server admin:

```bash
l8b domain set app.example.com --project myapp   # custom domain for the project (manage)
l8b domain remove --project myapp                # detach it again
l8b platform domain set example.com # change the server's platform domain (admin)
l8b platform domain show
```

Backup (see [backup.md](../topics/backup.md)):

```bash
l8b backup status | enable | disable
l8b backup add-s3 | remove-s3
l8b backup restore | revert
```

### `l8b dest`

Manage named deploy destinations — server + project pairs stored in `l8b.toml` (shared, with `--commit`) and the gitignored `l8b.local.toml`. Every command follows the `active` destination; `ship` offers the list when several exist.

```bash
l8b dest list                                  # name, server, project, origin, active
l8b dest add sandbox --server http://localhost:5080 --project myapp
l8b dest add prod --server https://dash.example.com --commit   # shared via l8b.toml
l8b dest use sandbox                           # move the active pointer
l8b dest rm old-staging
```

Details and the full flow: [the `l8b ship` flow](../topics/ship.md).

### `l8b config set`

Store a server's token so you don't need to pass it every time. Both flags are required together — one without the other is an error:

```bash
l8b config set --server https://l8bin.example.com --token your-token-here
```

Credentials live in `~/.config/litebin/config.toml`, one entry per server (a stored token, or the session cookie from `l8b login`):

```toml
default = "https://l8bin.example.com"

[servers."https://l8bin.example.com"]
token = "your-token-here"
```

### `l8b config show`

Display the current configuration.

```bash
l8b config show
```

### `l8b cleanup`

Clean up leftover build artifacts (temp generated dockerignore files from interrupted builds).

```bash
l8b cleanup                       # current directory
l8b cleanup ./services/frontend   # or a project directory
```

## Managing running projects

```bash
l8b list                       # all projects, running-first, with URLs
l8b status --project myapp     # detailed status
l8b status --project myapp --wait --healthy   # exit 0 only when serving 2xx
l8b logs myapp                 # container logs (--tail N, --service S, --deploy)
l8b url myapp                  # the project's managed URL
l8b stop myapp                 # idempotent
l8b start myapp                # polls until running
l8b restart myapp              # recreates containers (applies pending .env changes)
l8b env list myapp             # env keys, masked previews only
l8b env push myapp --file .env.production --apply   # push secrets + apply
l8b domain set app.example.com --project myapp   # custom domain (also: domain remove)
l8b delete myapp --yes         # removes project, containers, and volumes (admin)
```

### Lifecycle actions & Docker equivalents

| Dashboard / CLI action | What LiteBin does | Docker / Compose equivalent |
|---|---|---|
| **Start** (`l8b start`) | Starts stopped container(s) without pulling | `docker compose start` (or `up --no-recreate --pull missing`) |
| **Stop** (`l8b stop`) | Stops running container(s) | `docker compose stop` |
| **Restart** (`l8b restart`) | Stops, removes, and recreates container(s) with the current local image + latest `.env`/config (per-service **Restart** in the Services modal does this for one compose service) | `docker compose up -d --force-recreate --pull missing` |
| **Redeploy** (`l8b deploy` / `l8b ship`) | Pulls a newer image from the registry (when **Pull latest image** is checked or `--pull` is passed) and recreates container(s); `--build` forces local `build:` even when `image:` is set | `docker compose up -d --pull always --force-recreate` (or `--build` when building) |

### Machine-readable output

Add `--json` (or set `L8B_JSON=1`) to any command for a single JSON object on
stdout with progress suppressed:

```json
{"ok": true, "project_id": "myapp", "status": "running", "url": "https://myapp.example.com"}
```

`deploy` also reports `https`: `ready`, `pending` (still being set up), `dns` (the address doesn't point to the server yet) or `failed`. It is left out for background projects and on servers that don't report it. See [HTTPS](../topics/ship.md#https).

Failures print `{"ok": false, "error": {"message": "...", "hint": "<recovery command>"}}` and exit 1. `status --wait` and `--healthy` exit non-zero when the project isn't up — designed for scripts and coding agents.

## Configuration priority

The server a command talks to, highest priority first:

1. **CLI flags** (`--server`, `--token`)
2. **Environment variables** (`L8B_SERVER`, `L8B_TOKEN`)
3. **The active destination** (`l8b dest use`; see `l8b dest` above)
4. **`l8b.toml`** in the project directory (`server`)
5. **The stored login** — `~/.config/litebin/config.toml` keeps one entry per server, holding its token or session cookie. With several servers stored and nothing above naming one, the command refuses and lists them.

## Deploy flow

**Interactive** (recommended for first deploy):

```
l8b ship          # guided: create project, generate token, build, deploy
```

**Non-interactive** (CI/CD, scripts):

```
l8b deploy --project myapp --port 3000
```

1. **Build** — Docker build (or Railpack) with image tag `l8b/myapp:latest`
2. **Save** — `docker save` to a temp tar file
3. **Upload** — POST tar to `/images/upload` on the server
4. **Deploy** — POST to `/deploy` on the server, which starts the container

## GitHub Actions

The dashboard can manage the whole thing — `Settings → GitHub` connects a GitHub App (or PAT), and Deploy → GitHub repo writes the workflow + secrets into your repo for you ([github-connect.md](../topics/github-connect.md)).

To wire it by hand, see [l8bin-action](https://github.com/mtsandeep/l8bin-action) for the reusable composite action:

```yaml
- uses: mtsandeep/l8bin-action@v1
  with:
    server: ${{ secrets.L8B_SERVER }}
    token: ${{ secrets.L8B_TOKEN_MYAPP }}
    project_id: myapp
    # port: 3000               # optional — omit to detect from the Dockerfile EXPOSE
    # compose: true            # multi-service repos
    # services: api,worker     # target services only (compose)
```

The action reports the deployed URL as its `url` output.

## Config file location

| Platform | Path |
|----------|------|
| Linux | `~/.config/litebin/config.toml` |
| macOS | `~/Library/Application Support/litebin/config.toml` |
| Windows | `%APPDATA%\litebin\config.toml` |
