# Release Process

LiteBin uses [cargo-release](https://github.com/crate-ci/cargo-release) to keep all crates in sync with a single version number and auto-update the changelog.

## Setup

```bash
cargo install cargo-release
```

## How it works

All crates share a single version defined in the workspace root (`Cargo.toml`):

```toml
[workspace.package]
version = "0.1.0"
```

Each member inherits it:

```toml
[package]
version = { workspace = true }
```

When you run `cargo-release`, it:

1. Updates the changelog (moves `[Unreleased]` entries to the new version)
2. Bumps the version in **all** `Cargo.toml` files
3. Updates `Cargo.lock` and `npm/package.json` (the `l8bin-mcp` shim version)
4. Commits: `chore: release v<version>`
5. Creates git tag `v<version>` locally (`release.toml` sets `push = false`)
6. **You push** the commit and tag (`git push --follow-tags`) — nothing is published until you do
7. The `release.yml` GitHub Action picks up the tag and builds all artifacts
8. The `publish-npm.yml` workflow publishes the `l8bin-mcp` npm shim with the same version (via npm Trusted Publishing — no token secret; prereleases are skipped). It chains on the Release workflow via `workflow_run`, because releases created with `GITHUB_TOKEN` do not fire `release` events

**You do not need to manually tag commits or edit the changelog header.** `cargo-release` handles the changelog, the versions, the commit, and the tag; pushing is the one step left to you.

## Changelog

We maintain a single `CHANGELOG.md` at the workspace root (not per-crate) since LiteBin ships as one unit.

### Format

```markdown
## [Unreleased]

### Added
- New feature description

### Changed
- Change description

### Fixed
- Bug fix description

## [0.1.5] - 2026-04-10

### Added
- ...

### Changed
- ...
```

### How to update

During development, add entries under `## [Unreleased]` in the appropriate section (`Added`, `Changed`, or `Fixed`). That's it — don't create version headers or dates manually. `cargo-release` handles that on release.

### What happens on release

When you run `cargo-release`, it finds `## [Unreleased]` and transforms it into:

```markdown
## [Unreleased]

## [0.1.6] - 2026-04-10

### Added
- (your entries move here)
...
```

The old unreleased content becomes the new version entry, and a fresh empty `[Unreleased]` is created for the next cycle.

### Why the config is in cli/Cargo.toml

`cargo-release` applies workspace-level config to every crate. If changelog replacements were in `release.toml`, it would try to find `CHANGELOG.md` in each crate's directory (`litebin-common/`, `orchestrator/`, etc.) and fail. Instead, the replacement config lives only in `cli/Cargo.toml` (as `[package.metadata.release]`), so only the `l8b` package runs it, pointing at `../CHANGELOG.md`. This is a workaround for the fact that `cargo-release` is designed for per-crate changelogs, while we use a single repo-level one.

## Making a release

### Patch release (bug fix) — `0.1.0` -> `0.1.1`

```bash
cargo release patch
```

### Minor release (new feature) — `0.1.0` -> `0.2.0`

```bash
cargo release minor
```

### Major release (breaking change) — `0.1.0` -> `1.0.0`

```bash
cargo release major
```

### Beta release — `0.4.28` -> `0.4.29-beta.1`

```bash
cargo release beta          # iterate: beta.2, beta.3 … betas never touch the changelog
cargo release patch         # finalize (or `release`): strips the pre-release and cuts the whole cycle into one `## [0.4.29]` section
```

Betas are GitHub **pre-releases** (release.yml sets the flag for tags containing `-`), so `releases/latest` and every installed system stay on stable. Test a beta with the installer's update flow: option 2 → "Enter version" → e.g. `v0.4.29-beta.1`. The installer knows a pre-release outranks the older stable and never offers a downgrade; the dashboard's About panel shows an amber *pre-release* chip. The changelog cut runs on stable releases only (the replacement omits `prerelease = true`) — entries accumulate under `## [Unreleased]` for the whole cycle, the stable release cuts them all into the single `## [X.Y.Z]` section, and pre-release GitHub notes fall back to the cumulative `[Unreleased]` section (config lives in `cli/Cargo.toml`, see below).

### Dry run (preview without changing anything)

```bash
cargo release patch --dry-run
```

This shows exactly what files would change without making any commits or tags.

## What gets built

The GitHub Action (`release.yml`) builds on tag push (`v*`):

| Artifact | Platforms |
|---|---|
| `l8b` (CLI) | linux x86_64, linux aarch64, macOS x86_64, macOS aarch64, Windows x86_64 |
| `litebin-orchestrator` | linux x86_64, linux aarch64 |
| `litebin-agent` | linux x86_64, linux aarch64 |
| Dashboard (tar.gz + zip) | Static assets |
| Docker images (`mtsandeep/l8bin:<tag>-orchestrator`, `-agent`, `-dashboard`) | linux amd64, linux arm64 |
| Manual Docker Compose bundle (`docker-compose.yml`, `env.example`, `Caddyfile`) | Version-stamped release assets |
| Generated docs (`openapi.json`, `cli-reference.md`, `llms-full.txt`) | Produced from the release binaries; the docs site and agents read them from the release |
| `checksums.txt`, `install.sh`, `install-windows.ps1` | SHA-256 sums for every asset, and the installer scripts |

### Docker Hub repository

The `publish-images` job pushes the runtime images to the public Docker Hub repository `mtsandeep/l8bin` using tags pinned to the release tag (`v<version>-orchestrator`, `v<version>-agent`, `v<version>-dashboard`). It also syncs the repository description from `dockerhub/README.md` with `peter-evans/dockerhub-description`. The same folder holds the manual Compose files (`docker-compose.yml`, `Caddyfile`, `.env.example`). `cargo-release` updates their version references from `cli/Cargo.toml` `pre-release-replacements` before committing the tag; the release job copies them to GitHub release assets (`docker-compose.yml`, `env.example`, `Caddyfile`) and verifies they match the release tag. The Docker Hub README downloads them from `releases/latest/download/`.

## Version in running services

- **CLI**: `l8b --version`
- **Orchestrator**: `GET /meta` returns `version` (`GET /health` returns only `{ status }`)
- **Agent**: `GET /health` returns `version` in the `HealthReport`

All use `env!("CARGO_PKG_VERSION")` which is set at compile time from the workspace version.

## Workflow summary

```
1. Make your changes on main
2. Add changelog entries under ## [Unreleased] in CHANGELOG.md
3. Ensure everything builds: cargo build --workspace
4. Run tests: cargo test --workspace
5. Release: cargo release patch  (or minor/major/beta — add --execute to skip the confirmation)
6. CI builds and publishes to GitHub Releases automatically
   (beta tags publish as pre-releases; stable installs never see them)
7. The npm shim (l8bin-mcp) publishes automatically with the same version
```
