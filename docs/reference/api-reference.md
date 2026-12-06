# API Reference

## Orchestrator API

Base URL: `https://l8bin.example.com` (or `http://l8bin.localhost` locally — plain HTTP; the local HTTPS cert is Caddy's self-signed one)

**The endpoint-by-endpoint reference lives in the generated OpenAPI spec** — every operation with its parameters, auth, and response schemas:

- **Interactive docs**: `/docs` on your server (Scalar UI), rendered from `/openapi.json`
- **Raw spec**: [`openapi.json`](../openapi.json) (OpenAPI 3.1, regenerated from source on every release via utoipa — always current)
- Feature docs add context per area: [backup.md](../topics/backup.md), [github-connect.md](../topics/github-connect.md), [ai-native.md](../topics/ai-native.md)

Each operation's `security` in the spec says which credential it takes — `session_auth`, `bearer_token`, both, or none. This page covers the scopes.

### Authentication

Two methods:

- **Session cookie** (dashboard, `l8b login`) — full access to everything.
- **Access token** (`Authorization: Bearer <token>`) — scoped, cumulative access levels: `read < deploy < manage < admin`.

| Scope | Cumulatively allows |
|---|---|
| `read` | See state: project list/get, stats, logs, deploy-logs, disk-usage, node list, `/meta`, `/whoami` |
| `deploy` | read + ship code: `/deploy`, `/deploy/compose`, `/compose/validate`, `/images/*` |
| `manage` | deploy + operate apps: stop/start/recreate, service ops, project/service settings, routes, capabilities, env writes |
| `admin` | manage + destructive/platform: project delete, volume deletes, node lifecycle, global settings, backup, updates, GitHub connections |

Notes:

- Tokens are global or bound to a single project (`project_id`); project-bound tokens can only access that project's `/projects/{id}/…` paths (plus `/meta` and `/whoami`).
- Session-only routes reject tokens, even `admin` ones: `POST /projects` (deploys stage new projects instead), `/deploy-tokens` (create, list, revoke — tokens must not mint tokens), `/registries` management, `/auth/me`, `/auth/logout`, `/auth/change-password`, `/auth/device*`, `GET /status`, `GET /version/latest`. `POST /auth/login` gets a cookie for those.
- Read-only tokens cannot deploy. Unauthenticated calls return `401` JSON.
- Every response is JSON; errors are `{"error": "…"}` with a fitting HTTP status.

---

## Agent API

The orchestrator ↔ agent protocol is a typed wire contract (`litebin-common/src/agent_api.rs`) — not part of the public HTTP API. See the "Agent API (Typed Wire Contract)" section in [development.md](../dev/development.md).
