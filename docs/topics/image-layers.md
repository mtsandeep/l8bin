# Image Layers & Incremental Deploy

LiteBin tracks Docker image layers by **diffID** — per image (its ordered layer stack) and per node (the diffIDs its Docker store already has). That manifest drives two features:

- **Incremental image upload** — when the CLI deploys a locally built image, it sends only the layers the target node lacks instead of the whole tar.
- **Layer-addressed directory exports** — exported projects store images as one shared OCI image layout, so shared base layers exist once on disk and external backup tools (restic) deduplicate them naturally.

Both paths degrade to the whole-image flow whenever layer data is unavailable, so older CLIs, masters and agents keep working unchanged.

## Image identity

| Term | Meaning |
|---|---|
| image ID | `sha256:<config digest>` — the reference LiteBin records for a locally pushed image |
| diffID | `sha256:<sha256 of the uncompressed layer tar>` — `RootFS.Layers[i]` from `docker image inspect` |
| compressed digest | digest of the compressed layer blob (what a registry or OCI layout addresses) |
| repo digest | `RepoDigests` — registry manifest digest; registry images only |
| layer stack | ordered diffIDs, base → app |

- The image ID is derived from the image config, so it is resolvable per Docker store; LiteBin resolves it on the node after load (`inspect_image_id`).
- A registry image (`name:tag` in the project) stays a manifest reference in exports. Its `RepoDigests` are not recorded and its blobs are not captured.
- diffID is the cross-node identity used for negotiation: it is a hash of layer content, independent of how a layer was compressed or transported.

## Layer manifest & node inventory

Cached in SQLite (migration `0041_image_layers.sql`):

```sql
CREATE TABLE image_layers (
  image_id   TEXT PRIMARY KEY,   -- sha256:<config digest>
  layers     TEXT NOT NULL,      -- JSON array of diffIDs, bottom → top
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE node_layers (
  node_id      TEXT PRIMARY KEY,
  layers       TEXT NOT NULL,    -- JSON array — union of diffIDs on the node, sorted
  refreshed_at INTEGER NOT NULL  -- unix epoch seconds
);
```

### Refresh rules

- `node_layers` is served while `now - refreshed_at < 60 s` (`NODE_LAYERS_TTL_SECS`); `?refresh=true` forces a fresh read from the node. Unknown node → 404.
- `image_layers` is a write-through cache on every successful resolve. An image ID's layer stack is immutable, so there is no TTL.
- A node read failure is surfaced (5xx) when the cache is stale — a stale answer is never hidden.

### API

Master endpoints (`require_read` scope):

- `GET /images/layers?image=<ref>&node_id=<id>&refresh=<bool>` → `{ image_id, layers: [diffID…] }` — resolves the ref on the node (default `local`) and writes through to `image_layers`. When the node is unreachable and the ref is already a `sha256:` image ID, the recorded manifest answers instead.
- `GET /nodes/{id}/layers?refresh=<bool>` → `{ node_id, layers: [diffID…], refreshed_at }` — the node inventory, cached as above.
- `POST /nodes/{id}/layers/check` `{ "layers": [diffID…] }` → `{ present: [...], missing: [...] }`. Entries must be `sha256:` refs (400 otherwise).

Agent endpoints (mTLS internal):

- `GET /images/layers?image=<ref>` → `{ image_id, layers }`
- `GET /images/layers/all` → `{ layers: [diffID…] }` — sorted union across every image in the node's Docker store (`list_images` → inspect; failed inspects are skipped).

The local node runs the same logic in-process through `DockerManager` (`inspect_image_layers`, `node_layer_inventory`). An agent without these endpoints yields a 503 for node layer calls; upload plans simply fall back to the full tar.

## Incremental image upload

The CLI always builds locally (`docker build` or railpack) and runs `docker save`. From that save tar it carves upload assets with `image_layout::prepare_upload_assets`:

- `config.json` — the image config (its sha256 is the image ID)
- the OCI manifest blob (its sha256 is the manifest digest)
- one `layers/<diffID>.tar.gz` per layer

Nothing image-related is derived on the server: the CLI sends only a digest list as metadata, and the master decides what is missing.

```
POST /images/upload-target {
  project_id, image_id,
  layers: [diffID…], config_digest, manifest_digest
}
→ { …upload target…,
    layers: { image_present, image_id?, missing_layers, artifacts } }  (field absent = full tar)
```

**Who decides:** `plan_layer_upload` in the master first checks whether `config_digest` or `manifest_digest` (containerd-backed Docker indexes OCI images by manifest digest) is already on the target node — the tag is never used, since a node can hold an older build under the same tag. If present, `image_present` is true (with the resolved `image_id`) and the CLI uploads nothing. Otherwise it reads the node's layer inventory (above) and returns `missing_layers` plus `artifacts` = missing layers + config digest + manifest digest. When `0` layers match on the node (or in relay mode when the image isn't already present), the master mints a plain session and the CLI sends the full tar directly. Docker's store on the node is the source of truth.

**Upload:** the same token session as the whole-tar flow, with per-artifact routes:

```
GET  {base}/{token}/blob/{digest}/status
POST {base}/{token}/blob/{digest}/chunk/{index}      (same chunk size, resume and retry as the tar)
POST {base}/{token}/blob/{digest}/commit
POST {base}/{token}/commit                            (image commit: assemble + load)
```

- `blob/commit` verifies the artifact before keeping it: layer chunks are gunzipped, sha256-hashed and compared with the diffID, then stored decompressed under `<staging>/<key>-layers/blobs/<hex>`; config and manifest are stored raw against their sha256. Digests outside the session's `artifacts` are refused.
- Chunks live under `<staging>/<key>-layers/<hex>/<i>`; verified blobs under `<staging>/<key>-layers/blobs/<hex>`. The entire `<key>-layers` directory is removed when `purge` runs after a successful image commit.

**Assembly and load:** the final commit calls `DockerManager::hydrate_layers_to_blobstore` to export any already-present layers from the node's local Docker store into the session's `blobs/` directory, then `image_layout::write_partial_image_tar` packs `oci-layout`, a single-manifest `index.json`, a docker-compat `manifest.json`, the manifest/config blobs, and all layer blobs (matching either compressed `blob_hex` or uncompressed `diffID`, rewriting the tar's OCI manifest/index to `diffID`s when needed). The receiver then runs `load_partial_image`, which loads the tar via `docker load` and resolves the image ID Docker reports back (falling back to `config_digest`). Local masters assemble in `commit_layers_local`; direct-upload agents assemble in their own commit handler (relay uploads use full tar unless `image_present` is true).

**Fallback (never an error):**

| Situation | Behaviour |
|---|---|
| old CLI → any master | request has no `layers` field → unchanged whole-tar upload |
| new CLI → old master | response has no `layers` field (or 404) → full tar |
| old agent (no `/images/layers/all`) or unreachable node | inventory unavailable → no plan → full tar |
| client built no assets (unsupported save layout, railpack fallback) | full tar |
| any failure inside the layer path (chunk, verify, commit, assemble, load) | CLI requests a fresh plain target and uploads the full tar; nothing is left half-loaded |

**Scope:** savings are transfer-only — the node still runs `docker load`. Registry pushes (`push_reg`) remain the incremental path when a registry push target is configured; layer upload is for the default no-registry flow.

## Directory exports

`POST /projects/{id}/export` accepts `layout`:

| Value | Result |
|---|---|
| `tar` (default) | `.l8b.tar.gz` bundle only — the existing export, importable and downloadable |
| `dir` | stable export directory `<exports>/<project-id>/` only |
| `both` | directory plus the bundle packed from it |

The dashboard export modal stays tar-only; `dir` gives external backup tools a stable tree to pull.

```
<exports>/<project-id>/          stable path, replaced atomically (stage → rename)
  manifest.json        ExportManifest v3
  MANIFEST.sha256      sha256 of manifest.json
  project/             project dir tree
  volumes/<slug>/      volume data trees
  images/              OCI image layout: oci-layout, index.json, blobs/sha256/*
  LAST_OK              commit marker, written last

<exports>/<project-id>-<ts>.l8b.tar.gz    packed from the directory (layout tar / both)
```

- **Pipeline:** build the manifest header → stop the project → capture the project tree and volume trees → release the hold and restart the source → capture images from the live Docker store (no stop needed) → write `manifest.json`, `MANIFEST.sha256` and `LAST_OK` → rename the staging dir into place → pack the bundle from it when requested. The staging dir is a hidden `.part` name inside the exports folder and is removed on any error.
- **Bundle entries:** `project.tar` and `volumes/<slug>.tar` are tars of the directory trees using the entry prefixes import expects (`{project_id}/…`, `volume/…`). Bundle entry order is `manifest.json`, `project.tar`, volumes, images.
- **Images:** captured layer-addressed into one OCI image layout (`images/`) — config, manifest and layer blobs keyed by digest (`blobs/sha256/<hex>`), so shared layers exist once across a project's images. Docker 25+ `docker save` already emits this layout and is split into the store; legacy `<id>/layer.tar` saves are normalized (layer tar stored under its diffID, config blob, synthesized OCI manifest). `images[].layers` records the ordered diffIDs from the config; `images[].manifest_digest` names the OCI manifest blob. The layout carries no custom annotations — `manifest.json`'s `images[].ref` ↔ `manifest_digest` is the only LiteBin mapping.
- **Bundle image entries:** `images/<slug>.tar` is rebuilt from that directory (oci-layout + single-manifest index + docker-compat `manifest.json` + the image's blobs) and loads with `docker load`.
- **Manifest v3:** `payloads[]` records per-payload `sha256` (canonical tree hash) and `size_bytes` for `project` and each volume. Added fields are `#[serde(default)]`, so v1/v2 bundles still import.
- **Flags:** `include_env` (`.env.l8bin` is always excluded at the top level), `include_volumes`, `include_images` (default true; off skips image capture and sets `images[].file = None`).
- **Exports API:** `GET /exports` lists committed directories (those with `LAST_OK`) with `kind: "dir"` beside bundles (`kind: "tar"`); hidden staging and incomplete directories are skipped. `DELETE /exports/{name}` removes either. Download is tar-only — directories are read on disk (`400` for a directory). An export job exposes `directory` when a directory was kept; `artifact` stays the tar name.
- **Directory sync API:** `GET /exports/dirs/{dir}` returns the committed directory's entries sorted by path (`path`, `kind` file/dir/symlink, `size`, `mode`, `sha256`, symlink `target`). File hashes are computed on request; blobs under `images/blobs/sha256/<hex>` use the filename digest without reading the file. `GET /exports/dirs/{dir}/file?path=...` streams one regular file as `application/octet-stream`; absolute/traversal paths, symlinks and directories are rejected. Both endpoints are manage-scope, read-only, and refuse directories without `LAST_OK`.

## Related docs

- [Registries](registries.md) — registry push/pull, the alternative incremental deploy path when a push target is configured.
- [Backup](backup.md) — LiteBin's own backup feature (platform SQLite DB via Litestream). Project export directories serve external backup tools; they are not LiteBin's platform backup.
- [Multi-service](multi-service.md) — `group_build_infos` shares one image build/upload across services with identical build contexts.
- [CLI reference](../reference/cli.md) — `l8b ship`, `l8b deploy`, `l8b build` flags.

## Implementation map

| Area | Code |
|---|---|
| layer manifest + inventory helpers | `litebin-common/src/docker/image.rs` (`inspect_image_layers`, `node_layer_inventory`) |
| agent layer endpoints | `agent/src/routes/images.rs`, `litebin-common/src/agent_api.rs` |
| master layer endpoints + cache | `orchestrator/src/routes/nodes/images.rs`, `orchestrator/src/routes/images.rs` |
| OCI layout, upload assets, partial tar, blob verify/store | `litebin-common/src/image_layout/{mod,archive,assets}.rs` |
| upload store (layer sessions, blob routes) | `litebin-common/src/upload.rs` |
| upload target plan, blob handlers, assembled commit | `orchestrator/src/routes/images.rs`, `agent/src/routes/upload.rs` |
| export directory pipeline, manifests, OCI capture, `/exports` | `orchestrator/src/copy_engine/{export_dir,tree,manifest,bundle}.rs`, `orchestrator/src/routes/manage/handlers/export.rs`, `orchestrator/src/routes/exports.rs` |
| CLI build assets + upload flow | `cli/src/build/{mod,dockerbuild}.rs`, `cli/src/upload.rs`, `cli/src/auth.rs` |
