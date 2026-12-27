# Installing External Apps Safely

LiteBin runs compose files the way Docker would — host bind mounts pass through, ports map as written, services talk over their own network. That flexibility is deliberate: your own apps should work exactly as they do on your machine.

This guide is about the other moment: installing an app **you didn't write** — a compose file from a README, a one-line install script, an AI agent's suggestion. Compose files are code. What follows is a short review checklist, what LiteBin contains by default, and the habits that keep a node healthy.

---

## What to check before deploying

The deploy form (dashboard) and `l8b ship` print a compatibility report of everything LiteBin noticed. Read it once — then check these fields in the compose file itself:

| Field | Why it matters |
| :--- | :--- |
| `volumes` with absolute host paths | `/:/host-root` or `/etc:/etc` gives the container the host filesystem. Fine for your own tooling; for external apps prefer named volumes or `./`-relative binds, which LiteBin scopes under `projects/<id>/`. |
| `/var/run/docker.sock` | The container can control Docker on the node. LiteBin never passes the raw socket: it requires an explicit **docker-observe** grant and replaces the socket with a read-only, endpoint-allowlisted proxy. Decide if the app truly needs it. |
| `network_mode: host` | The container shares the host network namespace and its listeners bind the host directly. Requires background mode and a **host-network** grant. |
| `env_file` | What files does the app expect, and are *you* the source of those secrets? LiteBin loads them from the project directory only — see [env_file support](env-secrets.md#compose-env_file-support-multi-service). When writing your own, keep secrets in `.env` and build inputs in `.env.build` so the sensitive file never enters the build — see [splitting build-time env](env-secrets.md#split-build-time-env-into-a-separate-file-so-env-stays-out-of-the-image). |
| `ports` | What ends up publicly reachable? Only the selected public service gets an HTTP route; extra `HOST:CONTAINER` mappings prompt for the **raw-ports** capability. |
| `image` | Registry and namespace you trust; `:latest` moves under your feet. Locally-built images can't be re-pulled on redeploy. |

Fields that would silently escalate elsewhere — `privileged`, `devices`, `pid`, custom `networks`, `sysctls` — are reported as **unsupported** and the deploy stops, so an external app can't sneak them past you.

---

## What LiteBin contains by default

Nothing below needs configuration; it is the same for every project.

| Boundary | Behavior |
| :--- | :--- |
| Container hardening | ALL Linux capabilities dropped, a curated set added, `no-new-privileges`, capped json-file logging |
| Networking | Each project gets its own bridge network — its services reach each other, nothing else |
| Naming | Containers `litebin-<project>.<service>`, named volumes `litebin_<project>_…`, relative binds under `projects/<id>/` |
| Env file reads | `env_file:` paths are confined to `projects/<id>/` — LiteBin never reads host paths for env, unlike local Docker |
| Privileges | Anything beyond the defaults (docker-observe, raw-ports, host-network) is granted **per project**, shown with the reason it was requested, and revocable from the dashboard |

The model: for **your own apps**, the flexibility is yours — mounts, ports and networking behave like Docker so apps run unmodified. For **someone else's app**, the capability prompts are your review gates, and everything LiteBin does on the app's behalf stays inside the project directory.

---

## Runtime env lives in one place — and travels with backups

All of a project's environment state sits in one directory on the node that runs it:

```text
projects/<project_id>/
├── compose.yaml      <-- as deployed
├── .env              <-- runtime secrets (placeholder until you push one)
├── api.env           <-- compose env_file uploads (flat names)
├── sub/…             <-- subdirectory env_file references you placed manually
└── .env.l8bin        <-- auto snapshot of what the container last started with
```

- **Findable**: one folder to inspect on the node — no hunting through container configs.
- **Backed up**: project backups capture this directory, so env travels with the app into restores and migrations.
- **Diffable**: `.env` vs `.env.l8bin` shows whether changes are pending a restart.
- **Keep secrets out of images**: files copied by a `COPY . .` build bake into image layers forever; runtime env does not. See [env & secrets](env-secrets.md).

---

## Habits that keep a node healthy

- **Don't fully trust an app? Give it its own node.** [Multi-server](multi-server.md) setups isolate agents behind mTLS; a noisy or compromised app on an agent node stays off your master.
- **Least-privilege tokens.** Use project-bound deploy tokens (`read`/`deploy`/`manage`) for CI and agents instead of a global admin session.
- **Pause at the checkpoint.** `l8b ship` stops at *Awaiting runtime configuration* and lists the env files the app wants — look at that list before starting containers.
- **Audit grants occasionally.** The dashboard shows which projects hold docker-observe, raw-ports, or host-network grants; revoke what's no longer needed.
- **Update.** LiteBin and Docker both ship security fixes; the installer and `l8b` update flows keep both current.

---

## See also

- [Security internals](security.md) — threat model, auth, mTLS, deploy tokens
- [Capabilities](capabilities.md) — what each grant unlocks and how approval works
- [Env & secrets](env-secrets.md) — build-time vs runtime env, `env_file` behavior
- [Volumes](volumes.md) — named volumes, bind mounts, cleanup
- [Project backup](project-backup.md) — what backups capture and how restore works
