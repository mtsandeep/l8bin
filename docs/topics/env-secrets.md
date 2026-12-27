# Environment & Secret Synchronization

LiteBin distinguishes between **Build-Time Secrets** (available to your app during image creation) and **Runtime Environment Variables** (injected when your container starts).

## Build-Time vs. Runtime
| Feature | Build-Time (CLI) | Runtime (Agent / Master) |
| :--- | :--- | :--- |
| **Command** | `l8b ship` / `l8b deploy` | Handled via server-side project folder |
| **Primary Use** | `NEXT_PUBLIC_*` variables, Static Site Gen | DB URLs, API Keys, Backend salts |
| **Visibility** | Baked into JS/HTML assets | Visible via environment variables |
| **Isolation** | Unique to the specific image build | Can be updated without rebuilding the image |
| **Mechanism** | Files into the build context (Dockerfile) or Railpack build secrets | Injected from `projects/<id>/.env` |

---

## Build-Time Secrets (The Build Phase)

LiteBin never modifies your local `.env` files — they are read only, exactly as they exist on disk.

### 1. Discovery & Selection
The CLI scans the project root for files matching `.env*` (excluding `.env.example`), sorted by precedence (`.env` first, `.local`/`.prod` last):
- **`l8b ship`** (interactive): shows the detected files and asks **Use these files** (default), **Pick specific files...**, or **Skip build env**. Passing `--secret` or `--no-env` skips the prompt.
- **`l8b deploy`** (non-interactive): includes all detected files automatically. Use `--no-env` to exclude them.

### Split build-time env into a separate file so `.env` stays out of the image

You decide which file feeds which side — the prompts above and the runtime checkpoint are the levers. The simplest split keeps two files, and the guarantee is straightforward: if the secret file is never picked into the build, it never enters the build context at all — so even a Dockerfile that does nothing special (a bare `COPY . .`) has nothing to bake. No multi-stage tricks or dockerignore hygiene required:

- **`.env`** — your **runtime secrets** (DB URLs, API keys, salts). This is already the default on the runtime side everywhere: `l8b env push` reads it without a flag, the runtime checkpoint offers it first, and it's what lands in `projects/<id>/.env`. Never select it in the build prompt.
- **`.env.build`** — variables the **image build** needs (e.g. `NEXT_PUBLIC_*`, versions, feature flags that are safe to bake in). Select only this file in the build prompt (**Pick specific files...**), or pass `--secret .env.build` in CI.

`build` beats `deploy` as a name because a deploy spans both building *and* running — `.env.deploy` wouldn't say which side it feeds.

Things to know:

- The build prompt lists **all** `.env*` files, including `.env` — the convention works by picking correctly: choose **Pick specific files... → `.env.build`**, or `--secret .env.build` / `--no-env` in CI.
- `.env.example` is never included in builds.
- Compose synergy: `env_file: .env` is the natural pairing. LiteBin already injects the pushed `.env` into every container at start, so the compose line just documents the intent — and that file is never uploaded by ship, because it *is* the runtime env.

### 2. How Files Reach the Build
- **Dockerfile builds**: the selected files are re-included in the Docker build context via a transient `<Dockerfile>.dockerignore` (removed after the build). Your files themselves are never touched. Note that a `COPY . .` in your Dockerfile **does bake them into image layers** — keep real secrets in runtime env (below), or split them out with the [`.env.build` convention](#split-build-time-env-into-a-separate-file-so-env-stays-out-of-the-image).
- **Railpack builds** (no Dockerfile): the selected files are parsed and passed to Railpack as build-time env — names on the command line, values through the CLI's environment. LiteBin itself writes none of them into the image; keep real secrets in runtime env (below).

### 3. Multi-Service (compose) Builds
- Services built by Railpack receive the union of root and service-directory env vars.
- Services with their own Dockerfile include only the `.env*` files in that service's build context (root files cannot be included there) — shared variables belong in runtime env.

---

## Runtime Secrets (Automatic Injection)

For variables that change between environments (like database passwords or internal salts) or that you want to manage manually on the server, LiteBin provides a **Runtime Secret** system.

### 0. Env API & CLI (recommended)

Runtime env is managed remotely with write-only values — plaintext is never
returned by the API:

```bash
# list keys (masked previews only)
l8b env list myapp

# push from a file (merge by default; --replace syncs exactly the file)
l8b env push myapp --file .env.production

# push decrypted secrets and apply immediately (recreates the container)
sops -d env.prod | l8b env push myapp --stdin --apply
```

API: `GET /projects/{id}/env` (read scope, masked + `pending_apply` flag) and
`PUT /projects/{id}/env` (manage scope) — see [api-reference.md](../reference/api-reference.md).
Storage stays the node-local `projects/<id>/.env` described below; changes
apply on the next container start (recreate).

### 1. Automatic Folder Creation
Upon the **first** deployment of any project, LiteBin stages the project and creates the runtime directory **before containers start**:
```text
litebin/
└── projects/
    └── <project_id>/
        ├── .env          <-- Created automatically (starts as a comment placeholder)
        └── .env.l8bin    <-- Created after first container start (env snapshot)
```

Interactive `l8b ship` moves the project from `pending` to `unconfigured`, then pauses with **Awaiting runtime configuration** so you can configure this file before containers start — push from a local `.env` (LiteBin writes it), place it on the server yourself (the path is shown; LiteBin waits), or skip. If your app needs no runtime env, choose skip/start immediately; the project then moves through `deploying` to `running`. Redeploys offer the same choice in a lighter form — **Skip, no changes to env** is the default (one Enter if you don't want changes) with an optional push that lands before the new containers start.

The initial `.env` contains only a comment instructing you to add your runtime variables. You can edit it at any time — LiteBin picks up changes on the next container start.

### 2. Where Runtime Secrets Live

Runtime secrets are stored on the machine that actually runs the container — **not** on the orchestrator.

| Setup | Container runs on | `.env` location | How to edit |
| :--- | :--- | :--- | :--- |
| **Any setup** | Any node | `litebin/projects/<id>/.env` on the node running the container | `l8b env push` / the env API (proxied over mTLS for agent nodes) |
| **Direct file edit** | Any node | same | Edit the file directly on the node (SSH or local) — same file, same effect |

> **Note:** The orchestrator never directly accesses an agent's filesystem — env writes to agent nodes go through the agent's own mTLS API. `l8b env push` works the same regardless of which node runs the container.

### 3. Manual Management & Injection
You can manually edit the `.env` file inside the project directory on the machine running your container.
- **Auto-Injection**: Every time the container starts (on deploy, recreate, or resume), the Master or Agent reads this file and injects its contents directly into the container's environment.
- **Auto-Detection of Changes**: LiteBin automatically detects when your `.env` has changed since the last container start. If the file has been modified, the container is recreated with the new values on the next wake-up — no manual recreate needed.

### 4. The `.env.l8bin` Snapshot File

Whenever LiteBin injects environment variables into a container, it saves a snapshot of the `.env` file as `.env.l8bin` in the same directory:

```text
litebin/
└── projects/
    └── <project_id>/
        ├── .env          <-- Your runtime secrets (edit this)
        └── .env.l8bin    <-- Auto-generated snapshot (do not edit)
```

**How it works:**
- On container start, LiteBin compares the hash of `.env` with `.env.l8bin`.
- **Same** → Fast path: the existing container is started as-is (instant).
- **Different** → Recreate: a new container is created with the updated env vars.
- After a successful create/recreate, `.env.l8bin` is updated to match the current `.env`.

**What this means for you:**
- Edit `.env` anytime — changes take effect automatically on the next container wake-up.
- You can visually compare `.env` and `.env.l8bin` to see if your changes are live.
- If the files match, your changes are already running. If they differ, they'll be picked up on next start.
- **Do not edit `.env.l8bin`** — it is auto-generated and will be overwritten.

### 5. Usage via CLI
On the first interactive `l8b ship`, the CLI stages the deployment, prints the runtime `.env` path on the selected node, and waits for confirmation before starting containers. If you pause, the image stays ready without starting; run `l8b ship` again, select the project, and choose **Resume deployment** (no rebuild required).

After a successful start, the same path remains available for later secret updates.

---

## Compose `env_file` Support (Multi-Service)

Docker Compose `env_file:` entries in your `compose.yaml` are honored. All three spec forms are supported:

```yaml
services:
  web:
    env_file: .env                      # single file
  api:
    env_file:
      - ./api.env                       # list — later files win for duplicate keys
      - path: ./optional.env
        required: false                 # silently skipped when missing
        format: raw                     # values used as-is, no ${VAR} expansion
```

### How it works
- **Resolution**: relative paths resolve beside `compose.yaml`, i.e. inside `projects/<id>/` on the node. Paths must stay inside the project directory — `..` escapes and outside absolute paths are rejected.
- **Upload**: during `l8b ship`, the CLI collects every `env_file` reference from your compose file and uploads the ones that exist locally as **flat files** (e.g. `api.env`) to the node, preserving their names. `.env` is skipped — it *is* the runtime env file. Subdirectory references (`config/api.env`) can't be auto-uploaded: create them on the node at `projects/<id>/config/api.env` (the checkpoint lists exactly what's missing).
- **Injection**: at container start, each service's env files are read and the variables are injected with docker's precedence — compose `environment:` wins, then env_file values, then the project runtime env fills the rest.
- **Interpolation**: unquoted and double-quoted values get `${VAR}` expansion (including `:-` / `:+` / `:?` forms and `$$`), resolved in compose's order: project runtime env first, then the service's compose `environment:` values, then keys defined earlier in the same or earlier env files (so `A=1` + `B=${A}x` works, and the runtime env wins if both define a key). Bare `VAR` lines inherit from that pool and are dropped when unset; `KEY: value` is accepted like `KEY=value`. Single-quoted values stay literal, and `format: raw` passes values as-is — quotes and `$` signs kept, no expansion (the `docker run --env-file` parser).
- **Missing files**: a missing file with `required: true` (the default) **fails container start** with the missing path — place it and start again. Deploy validation is lenient, so you can deploy first and add files before starting. The "Awaiting runtime configuration" checkpoint is the natural place to do this.
- **Fresh values on every (re)start**: env files are re-read whenever a service starts or is recreated — a deploy, start, or dashboard Recreate picks up edits without touching the image. (Wake only *starts* services that aren't already running; to apply env edits to a running compose project, use Recreate.)

> **Precedence note:** explicit compose `environment:` values now always win over pushed runtime env for multi-service projects, matching docker compose. If you previously relied on the runtime `.env` overriding an `environment:` key, move that override into the compose file (or remove the `environment:` entry).

---

## Usage Guide

### Interactive Selection
Simply run:
```bash
l8b ship
```
Detected `.env*` files are listed and included with one Enter keypress (**Use these files**), or pick a subset / skip build env entirely.

### Explicit Selection (CLI / CI)
Specify files manually with `--secret` (repeatable), or exclude build env entirely with `--no-env`:
```bash
l8b deploy --port 80 --secret .env --secret .env.production
l8b deploy --no-env
```

### Best Practices
- **Keep secrets local**: Always keep your active `.env` files in your `.gitignore`.
- **Split by role**: Keep runtime secrets in `.env` and build inputs in `.env.build`; in the build prompt pick only `.env.build` — see [splitting build-time env into a separate file](#split-build-time-env-into-a-separate-file-so-env-stays-out-of-the-image).
- **Manage sensitive keys at runtime**: Use the server-side `projects/<id>/.env` for sensitive backend credentials (like `SESSION_SECRET` or `DATABASE_URL`) to keep them out of your image builds entirely.
- **Recreate on change**: If your container is currently running, you can trigger a recreate from the Dashboard to apply env changes immediately. Otherwise, changes are picked up automatically on the next container wake-up.
