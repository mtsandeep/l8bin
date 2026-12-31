# Image Layers & Incremental Deploy

LiteBin tracks Docker image layers by **diffID** — per image (its ordered layer stack) and per node (the diffIDs its Docker store already has). That manifest drives two features:

- **Incremental image upload** — when the CLI deploys a locally built image, it sends only the layers the target node lacks instead of the whole tar.
- **Layer-addressed bundle images** — export bundles store a project's uploaded images as one shared OCI image layout, so layers shared between them exist once in the archive.

Both paths degrade to the whole-image flow whenever layer data is unavailable, so older CLIs, masters and agents keep working unchanged.

## Image identity

| Term | Meaning |
|---|---|
| image ID | the reference LiteBin records for a locally pushed image: `sha256:<config digest>` in Docker's older image store, `sha256:<manifest digest>` in the containerd store (default since Docker 29) |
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
    layers: { image_present, image_id?, missing_layers, artifacts },   (field absent = full tar)
    bundle: true }                                                     (artifacts can go up as one bundle)
```

**Who decides:** `plan_layer_upload` in the master first checks whether `config_digest` (the image ID in the older store) or `manifest_digest` (the image ID in the containerd store) is already on the target node — the tag is never used, since a node can hold an older build under the same tag. If present, `image_present` is true (with the resolved `image_id`) and the CLI uploads nothing. Otherwise it reads the node's layer inventory (above) and returns `missing_layers` plus `artifacts` = missing layers + config digest + manifest digest. When `0` layers match on the node (or in relay mode when the image isn't already present), the master mints a plain session and the CLI sends the full tar directly. The CLI packs that tar itself from the carved assets instead of sending the `docker save` output: a Dockerfile build is saved under an index whose digest changes on every build, so the containerd store would never recognise it again. Docker's store on the node is the source of truth.

**Upload:** the CLI packs the artifacts into one bundle, a plain tar whose entries are named by digest hex (layers gzip-compressed, config and manifest raw), and sends it through the whole-tar chunk routes. A change that fits one 16 MiB chunk takes three requests in total: `upload-target`, one chunk, `commit`.

```
GET  {base}/{token}/status                            (only when there is more than one chunk)
POST {base}/{token}/chunk/{index}
POST {base}/{token}/commit                            (unpack + verify, assemble + load)
→ { image_id, timings: { unpack_ms, export_ms, rebuild_ms, load_ms } }
```

- `commit` unpacks the bundle into `<staging>/<key>-layers/blobs/<hex>`. Layers are gunzipped, sha256-hashed and compared with the diffID. A layer that arrives as the very blob the manifest names is kept gzipped under that digest, so the manifest loads unchanged and stays the image ID; config and manifest are checked against their sha256. An unexpected, missing or mismatching entry refuses the whole bundle.
- Chunks carry `x-payload-sha256`, the hash of the whole payload. Staging is named by project, image, that hash and the chunk size, so a rerun resumes the same content and never mixes in chunks of another build. After a failed commit, staged chunks that don't match the hash are discarded.
- `timings` separates the export of layers the node already had, the rebuild of the image tar and `docker load`; the CLI prints them next to the sending time. `l8b ship` shows that line only in its [full output](ship.md#build-and-upload-output), such as with `--verbose`.

Without `bundle: true` (older master or agent) the CLI sends each artifact on its own:

```
GET  {base}/{token}/blob/{digest}/status              (only when there is more than one chunk)
POST {base}/{token}/blob/{digest}/chunk/{index}
POST {base}/{token}/blob/{digest}/commit
POST {base}/{token}/commit                            (image commit: assemble + load)
```

- `blob/commit` verifies the artifact before keeping it: layer chunks are gunzipped, sha256-hashed and compared with the diffID, then stored decompressed under `<staging>/<key>-layers/blobs/<hex>`; config and manifest are stored raw against their sha256. Digests outside the session's `artifacts` are refused.
- Chunks live under `<staging>/<key>-layers/<hex>/<i>`; verified blobs under `<staging>/<key>-layers/blobs/<hex>`. `<key>` includes the upload token here, so attempts never share a directory. The entire `<key>-layers` directory is removed when `purge` runs after a successful image commit.

**Assembly and load:** `image_layout::write_partial_image_tar` packs `oci-layout`, a single-manifest `index.json`, a docker-compat `manifest.json`, the manifest/config blobs, and the layer blobs the session holds (compressed `blob_hex` or uncompressed `diffID`, rewriting the tar's OCI manifest/index to `diffID`s when needed). The layers the node already has get there in one of two ways:

- **containerd store:** they are left out, and Docker takes them from its own store. Docker accepts such a tar even when a layer is missing, so `load_without_known_layers` then checks that Docker reports the image's content as available, and removes the image if not.
- **older store, or content not available:** `DockerManager::hydrate_layers_to_blobstore` first exports them from Docker into the session's `blobs/` directory, and the tar carries every layer.

`load_partial_image` loads the tar via `docker load` and resolves the image ID Docker reports back (falling back to `config_digest`). Masters (local uploads) and agents (direct uploads) share this code, `upload::commit_to_docker` (relay uploads use full tar unless `image_present` is true).

**Fallback:**

| Situation | Behaviour |
|---|---|
| old CLI → any master | request has no `layers` field → unchanged whole-tar upload |
| new CLI → old master | response has no `layers` field (or 404) → full tar |
| old agent (no `/images/layers/all`) or unreachable node | inventory unavailable → no plan → full tar |
| new CLI → master or agent without bundle support | response has no `bundle: true` → one upload per artifact |
| client built no assets (unsupported save layout, railpack fallback) | full tar |
| any failure inside the layer path (chunk, verify, commit, assemble, load) | CLI requests a fresh plain target and uploads the full tar; nothing is left half-loaded |
| connection lost while sending a bundle | the CLI stops; running the same command again resumes from the chunks already received |

**Scope:** savings are transfer-only — the node still runs `docker load`. Registry pushes (`push_reg`) remain the incremental path when a registry push target is configured; layer upload is for the default no-registry flow.

## Export bundles

`POST /projects/{id}/export` writes one flat archive (manifest v4) — the same bundle that moves projects between masters and that external backup tools pick up:

```
{id}-{timestamp}.l8b.tar.gz       gzip (level 1) over a tar; .l8b.tar.gz.age when age-encrypted
  manifest.json             ExportManifest v4 — durable project fields, services, volumes,
                            routes, capabilities, uploaded images, per-tree payload hashes, flags
  project/                  project directory tree (compose, metadata, .env unless excluded)
  volumes/<scoped>/         one flat tree per named volume
  images/                   uploaded images as one OCI image layout (oci-layout, index.json, blobs/sha256/*)
  manifest.footer.json      per-tree SHA-256 and size, written last
```

- **Pipeline:** build the manifest → stop the project → capture the project tree and volume trees into a transient stage → restart the source → capture images from the live Docker store (no stop needed) → stream the archive → delete the stage. The archive is written as `<name>.part` and renamed on success.
- **Images:** captured layer-addressed into one OCI image layout (`images/`) — config, manifest and layer blobs keyed by digest (`blobs/sha256/<hex>`), so layers shared by a project's images exist once. `images[].layers` records the ordered diffIDs from the config; `images[].manifest_digest` names the OCI manifest blob. Registry images are never captured — they pull at import.
- **Flags:** `include_env`, `include_volumes`, `include_images`, all default true. `.env.l8bin` is always dropped at the top level; with `include_env` off the other `.env*` files are dropped too. With images off, `images[].included` is `false` and the importing node must already have the image.
- **Integrity:** `manifest.footer.json` carries a canonical tree hash and byte size for each of `project`, `volumes/<scoped>`, and `images`.
- **API:** export runs as a job polled at `GET /exports/jobs/{id}`. `GET /exports` lists finished bundles, `GET /exports/{file}` downloads one, and `DELETE /exports/{file}` removes one. `POST /imports` accepts this archive and creates a new project — see [Multi-server](multi-server.md).

## Related docs

- [Registries](registries.md) — registry push/pull, the alternative incremental deploy path when a push target is configured.
- [Backup](backup.md) — LiteBin's platform backup (SQLite DB via Litestream). Project export bundles are separate; see [Project backup](project-backup.md).
- [Multi-service](multi-service.md) — `group_build_infos` shares one image build/upload across services with identical build contexts.
- [CLI reference](../reference/cli.md) — `l8b ship`, `l8b deploy`, `l8b build` flags.

## Implementation map

| Area | Code |
|---|---|
| layer manifest + inventory helpers | `litebin-common/src/docker/image.rs` (`inspect_image_layers`, `node_layer_inventory`) |
| agent layer endpoints | `agent/src/routes/images.rs`, `litebin-common/src/agent_api.rs` |
| master layer endpoints + cache | `orchestrator/src/routes/nodes/images.rs`, `orchestrator/src/routes/images.rs` |
| OCI layout, upload assets, bundle, partial tar, blob verify/store | `litebin-common/src/image_layout/{mod,archive,assets}.rs` |
| upload store (sessions, staging, shared commit) | `litebin-common/src/upload.rs` |
| upload target plan, chunk and blob handlers | `orchestrator/src/routes/images.rs`, `agent/src/routes/upload.rs` |
| export bundle pipeline (staging, tree capture, manifests, OCI image capture), `/exports` | `orchestrator/src/copy_engine/{bundle,staging,tree,manifest}.rs`, `orchestrator/src/routes/manage/handlers/export.rs`, `orchestrator/src/routes/exports.rs` |
| CLI build assets + upload flow | `cli/src/build/{mod,dockerbuild}.rs`, `cli/src/upload.rs`, `cli/src/auth.rs` |
