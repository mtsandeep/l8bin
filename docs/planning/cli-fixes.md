---
status: ongoing
---
# CLI fixes

Small CLI improvements, ordered by user impact. Each item stands on its own.

---

## High

- **`logs --follow`** — `l8b logs` has only `--tail/--service/--deploy`; no streaming. Every deploy CLI follows logs; add `-f/--follow`. **Needs a streaming endpoint first:** logs are served as fixed-tail JSON today (`orchestrator/src/routes/stats/logs.rs`), the agent returns plain-text tails, and the dashboard polls every 3 s — there is no SSE / WebSocket / chunked log route anywhere. Build it together with the roadmap's [real-time log streaming](roadmap.md#real-time-log-streaming) item.
- **`restart` recreates, doesn't restart** — it POSTs `/projects/{id}/recreate` (cli/src/commands/projects.rs:288) while the ship action menu calls the same thing "Recreate". Add a `recreate` command and keep `restart` as an alias — or split semantics if a true stop+start restart is ever wanted.
- **`login`/`setup` should prompt for the server** — both hard-require `--server` (clap `String`), so bare `l8b login` dies with a usage error. `ship` already prompts interactively (main.rs ship arm); make these consistent.

## Medium

- **`whoami` command** — surface `GET /whoami` (kind, scope, project binding) so users can ask "what can this token do". Ship already consumes it internally (`bound_token` in cli/src/ship/flow.rs).
- **`status` ignores the active destination** — it resolves the default project from `l8b.toml` alone (main.rs `Commands::Status`), while `deploy` and `env` go through `load_merged`, where the active destination wins. With destinations defined, `l8b status` reports the anchor project. Route it through `load_merged` like the others.
- **Shell completions** — `l8b completions bash|zsh|fish` via `clap_complete`.
- **`config set` repurpose** — today it means "add a credential headlessly" (requires both `--server` and `--token`, main.rs `ConfigAction::Set`). Either rename it, or make the store's `default` field real: a `l8b use <server>` global default that `pick_server` consults (currently written on every login, read only for display — with two or more stored logins and no flag, commands refuse as "ambiguous server" instead of falling back to it).

## Low

- **`cleanup`** — takes a positional path while every other command uses `--path`; also niche enough to fold into `doctor`.
- **Flag consistency** — `delete --yes` lacks `-y`; only `status --project` has `-p`. Pick one convention and apply it.
- **Stale doc comment** — projects.rs `domain_set` says `domain set <project> <domain>`; actual shape is `domain set <domain> -p <project>`.
- **`list` filters** — `--status` / `--node` once project counts grow past a screen.
