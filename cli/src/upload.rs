//! Resumable chunked image upload.
//!
//! The client asks the master for an upload target (`/images/upload-target`), then
//! chunks to `{base}/{token}/...`. For local/relay uploads the base is the master;
//! for direct uploads it is the agent's public URL with a pinned CA-trust client.
//! Each chunk retries automatically; running the command again resumes from the chunks the
//! server already has.
//!
//! Incremental layer upload: when the build produced layer assets, the target
//! request carries the diffID list and the server answers with a plan of missing
//! artifacts. Only those are uploaded, packed into one bundle that goes through the same
//! chunk routes as a full tar (servers without bundle support take them one by one via
//! `…/blob/{digest}/chunk/…`), then the image commit assembles and loads on the node.
//! A refused bundle or an absent plan falls back to the whole-tar upload.
//!
//! Chunk requests name the SHA-256 of the whole payload, so the server resumes only from
//! chunks of the same content.

use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::HumanBytes;
use litebin_common::image_layout::UploadAssets;
use litebin_common::upload::{
    AGENT_UPLOAD_PREFIX, CommitTimings, MASTER_UPLOAD_PREFIX, PAYLOAD_HASH_HEADER, TOTAL_CHUNKS_HEADER, blob_chunk_url,
    blob_commit_url, blob_status_url, chunk_url, commit_url, status_url,
};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::auth::{self, UploadTarget};

/// How the client prefers to upload. The broker makes the final call (e.g. a node
/// without a public IP falls back to relay regardless).
#[derive(Debug, Clone, Copy, clap::ValueEnum, PartialEq, Eq)]
pub enum UploadMode {
    /// Let the broker decide (direct when the node supports it, else relay/local).
    Auto,
    Direct,
    Relay,
}

impl UploadMode {
    fn hint(self) -> Option<&'static str> {
        match self {
            UploadMode::Auto => None,
            UploadMode::Direct => Some("direct"),
            UploadMode::Relay => Some("relay"),
        }
    }
}

pub struct UploadHandle {
    pub image_id: String,
    /// Node the broker placed the image on — echo it in the deploy request.
    pub node_id: Option<String>,
    /// What sending took; `None` when the node already had this exact image.
    pub sent: Option<Sent>,
}

/// Time spent on an upload after compression.
pub struct Sent {
    /// Size of what was sent.
    pub bytes: u64,
    /// The chunk requests.
    pub transfer: Duration,
    /// The commit, as measured by the server. `None` from servers that don't report it.
    pub load: Option<CommitTimings>,
}

impl Sent {
    /// e.g. `sent in 1.2s, loaded on the server in 4.6s (export 2.1s, rebuild 0.4s, load 2.0s)`.
    /// Without server timings this is empty: transfer time alone would hide the load.
    pub fn describe(&self) -> Option<String> {
        let load = self.load?;
        let secs = |ms: u64| format!("{:.1}s", Duration::from_millis(ms).as_secs_f64());
        let steps = [
            ("unpack", load.unpack_ms),
            ("export", load.export_ms),
            ("rebuild", load.rebuild_ms),
            ("load", load.load_ms),
        ];
        let steps: Vec<String> =
            steps.iter().filter(|(_, ms)| *ms >= 50).map(|(name, ms)| format!("{name} {}", secs(*ms))).collect();
        let detail = if steps.len() > 1 { format!(" ({})", steps.join(", ")) } else { String::new() };
        Some(format!(
            "sent in {:.1}s, loaded on the server in {}{detail}",
            self.transfer.as_secs_f64(),
            secs(load.total_ms())
        ))
    }
}

/// One chunked upload target: a whole payload (full tar or bundle, with its hex SHA-256)
/// or a single layer/config/manifest artifact.
#[derive(Clone, Copy)]
enum Scope<'a> {
    Payload(&'a str),
    Blob(&'a str),
}

fn status_url_for(base: &str, token: &str, scope: Scope<'_>) -> String {
    match scope {
        Scope::Payload(_) => status_url(base, token),
        Scope::Blob(digest) => blob_status_url(base, token, digest),
    }
}

fn commit_url_for(base: &str, token: &str, scope: Scope<'_>) -> String {
    match scope {
        Scope::Payload(_) => commit_url(base, token),
        Scope::Blob(digest) => blob_commit_url(base, token, digest),
    }
}

fn chunk_url_for(base: &str, token: &str, scope: Scope<'_>, index: u64) -> String {
    match scope {
        Scope::Payload(_) => chunk_url(base, token, index),
        Scope::Blob(digest) => blob_chunk_url(base, token, digest, index),
    }
}

/// Client + upload base URL for a resolved target (direct: pinned CA-trust client;
/// otherwise the master server).
fn resolve_target_client(
    client: &reqwest::Client,
    server: &str,
    target: &UploadTarget,
) -> Result<(reqwest::Client, String)> {
    if target.mode == "direct" {
        let ca_pem = target.ca_pem.as_deref().context("direct upload target did not include ca_pem")?;
        let base_url = target.base_url.as_deref().context("direct upload target did not include base_url")?;
        let url = reqwest::Url::parse(base_url).context("invalid direct base_url")?;
        let host = url.host_str().context("missing host in base_url")?;
        let ip: IpAddr =
            host.parse().with_context(|| format!("direct upload base_url host is not an IP address: '{host}'"))?;
        let client = crate::tls::direct_upload_client(ca_pem, ip)?;
        let base = format!("https://{}{}", crate::tls::DIRECT_HOST, AGENT_UPLOAD_PREFIX);
        Ok((client, base))
    } else {
        Ok((client.clone(), format!("{}{}", server.trim_end_matches('/'), MASTER_UPLOAD_PREFIX)))
    }
}

/// One progress line, silent in CI.
fn progress(ci_mode: bool, icon: impl std::fmt::Display, text: impl std::fmt::Display) {
    if !ci_mode {
        crate::live::step(icon, text);
    }
}

/// High-level entry: ask the master where to upload, build the right client for
/// that target, and run the chunked upload (layer-incremental when a plan comes back,
/// whole-tar otherwise). The caller prints the closing line.
#[allow(clippy::too_many_arguments)]
pub async fn upload_image(
    client: &reqwest::Client,
    server: &str,
    project_id: &str,
    tar_path: &Path,
    image_id: &str,
    node_id: Option<&str>,
    mode: UploadMode,
    ci_mode: bool,
    assets: Option<&UploadAssets>,
) -> Result<UploadHandle> {
    crate::live::status("Checking what the server already has");
    let target =
        auth::request_upload_target(client, server, project_id, image_id, node_id, mode.hint(), assets).await?;
    let (upload_client, base) = resolve_target_client(client, server, &target)?;

    // Incremental path: the server told us which artifacts the node lacks.
    if let (Some(plan), Some(assets)) = (&target.layers, assets) {
        if plan.image_present {
            progress(ci_mode, "🔍", "Checking litebin master — all layers present");
            let resolved_id = plan.image_id.clone().unwrap_or_else(|| assets.image_id.clone());
            return Ok(UploadHandle { image_id: resolved_id, node_id: target.node_id.clone(), sent: None });
        }
        let needed = plan.missing_layers.len();
        let total_layers = assets.layers.len();
        if needed == total_layers && total_layers > 0 {
            progress(
                ci_mode,
                "🔍",
                format!(
                    "Checking litebin master — 0 of {} already there, sending full image",
                    layer_count(total_layers)
                ),
            );
            let (gz_path, _guard) = ensure_full_tar_gz(tar_path, Some(assets), image_id)?;
            progress(ci_mode, "🗜️ ", format!("Compressed full image — {}", HumanBytes(tar_size(&gz_path))));
            progress(ci_mode, "↑".dimmed(), format!("Uploading {}", mode_label(&target.mode)));
            let (image_id, sent) = upload_payload(&upload_client, &base, &target, &gz_path).await?;
            return Ok(UploadHandle { image_id, node_id: target.node_id.clone(), sent: Some(sent) });
        }
        progress(
            ci_mode,
            "🔍",
            format!(
                "Checking litebin master — {} of {} already there, {needed} needed",
                total_layers.saturating_sub(needed),
                layer_count(total_layers)
            ),
        );
        if needed > 0 {
            crate::live::status(format!("Compressing {}", layer_count(needed)));
        }
        let materialized = materialize_artifacts(assets, &plan.artifacts);
        if let Ok(ref files) = materialized {
            let total_bytes: u64 = files.iter().filter_map(|(_, p)| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
            if needed == 0 {
                progress(ci_mode, "⏭️ ", "Skipping layers (0 needed)");
                progress(ci_mode, "↑ ", format!("Updating image config + manifest ({})", HumanBytes(total_bytes)));
            } else {
                progress(ci_mode, "🗜️ ", format!("Compressed {} — {}", layer_count(needed), HumanBytes(total_bytes)));
                progress(ci_mode, "↑ ", format!("Uploading {} + config + manifest", layer_count(needed)));
            }
        }
        let incremental_result = match materialized {
            Ok(files) if target.bundle => upload_bundle(&upload_client, &base, &target, &files, &assets.dir).await,
            Ok(files) => upload_artifacts(&upload_client, &base, &target, &files).await,
            Err(e) => Err(e),
        };
        match incremental_result {
            Ok((image_id, sent)) => {
                return Ok(UploadHandle { image_id, node_id: target.node_id.clone(), sent: Some(sent) });
            }
            // The server never answered, so a bigger upload won't fare better, and what it
            // already has of this one can be resumed.
            Err(e) if target.bundle && e.chain().any(|cause| cause.is::<reqwest::Error>()) => {
                return Err(e.context("upload interrupted; run the same command again to continue where it stopped"));
            }
            Err(e) => {
                progress(
                    ci_mode,
                    "!".yellow(),
                    format!("incremental upload failed ({e}); falling back to full image upload"),
                );
                // Fresh plain target — the server mints a whole-tar session for it.
                let fresh =
                    auth::request_upload_target(client, server, project_id, image_id, node_id, mode.hint(), None)
                        .await?;
                let (upload_client, base) = resolve_target_client(client, server, &fresh)?;
                let (gz_path, _guard) = ensure_full_tar_gz(tar_path, Some(assets), image_id)?;
                progress(ci_mode, "🗜️ ", format!("Compressed full image — {}", HumanBytes(tar_size(&gz_path))));
                progress(ci_mode, "↑ ", "Uploading full image");
                let (image_id, sent) = upload_payload(&upload_client, &base, &fresh, &gz_path).await?;
                return Ok(UploadHandle { image_id, node_id: fresh.node_id.clone(), sent: Some(sent) });
            }
        }
    }

    progress(ci_mode, "🔍", "Checking litebin master — layer data unavailable, sending full image");
    let (gz_path, _guard) = ensure_full_tar_gz(tar_path, assets, image_id)?;
    progress(ci_mode, "🗜️ ", format!("Compressed full image — {}", HumanBytes(tar_size(&gz_path))));
    progress(ci_mode, "↑".dimmed(), format!("Uploading {}", mode_label(&target.mode)));

    let (image_id, sent) = upload_payload(&upload_client, &base, &target, &gz_path).await?;
    Ok(UploadHandle { image_id, node_id: target.node_id.clone(), sent: Some(sent) })
}

/// `1 layer`, `2 layers`.
fn layer_count(n: usize) -> String {
    format!("{n} layer{}", if n == 1 { "" } else { "s" })
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "direct" => "direct to agent",
        "relay" => "via master (relay)",
        _ => "to master",
    }
}

/// Remove a lazily created temporary `.tar.gz` when dropped.
struct TempFileGuard(Option<std::path::PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Return the whole image as a gzip-compressed tar: packed from `assets` when there are any, so
/// the server can recognise the image next time, or else `tar_path` itself.
fn ensure_full_tar_gz(
    tar_path: &Path,
    assets: Option<&UploadAssets>,
    image_ref: &str,
) -> Result<(std::path::PathBuf, TempFileGuard)> {
    if tar_path.extension().and_then(|e| e.to_str()) == Some("gz") {
        return Ok((tar_path.to_path_buf(), TempFileGuard(None)));
    }
    let gz_name = format!("{}.gz", tar_path.file_name().unwrap_or_default().to_string_lossy());
    let gz_path = tar_path.with_file_name(gz_name);
    crate::live::status("Compressing the image");
    let packed = match assets {
        Some(assets) => assets.write_full_tar_gz(image_ref, &gz_path),
        None => litebin_common::image_layout::gzip_file(tar_path, &gz_path),
    };
    packed.with_context(|| format!("failed to compress image tar: {}", tar_path.display()))?;
    Ok((gz_path.clone(), TempFileGuard(Some(gz_path))))
}

fn tar_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Resolve (and lazily gzip-compress) only the artifacts the server requested.
fn materialize_artifacts(assets: &UploadAssets, artifacts: &[String]) -> Result<Vec<(String, std::path::PathBuf)>> {
    let mut out = Vec::with_capacity(artifacts.len());
    for digest in artifacts {
        let path = if digest == &assets.image_id {
            assets.config_path.clone()
        } else if digest == &assets.manifest_digest {
            assets.manifest_path.clone()
        } else {
            assets
                .ensure_layer_gz(digest)
                .with_context(|| format!("failed to compress layer {digest}"))?
                .with_context(|| format!("no local file for artifact {digest}"))?
        };
        out.push((digest.clone(), path));
    }
    Ok(out)
}

/// Send one payload (full tar or bundle) in chunks and commit the image.
async fn upload_payload(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    path: &Path,
) -> Result<(String, Sent)> {
    let bytes = tar_size(path);
    crate::live::status(format!("Uploading {} {}", HumanBytes(bytes), mode_label(&target.mode)));
    let sha256 = litebin_common::image_layout::hash_file(path)
        .with_context(|| format!("failed to hash upload: {}", path.display()))?;
    let outcome = chunked_upload(client, base, target, path, Scope::Payload(&sha256)).await?;
    let (image_id, load) = outcome.committed;
    Ok((image_id, Sent { bytes, transfer: outcome.transfer, load }))
}

/// Pack the planned artifacts into one bundle and send it as a single payload.
async fn upload_bundle(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    artifacts: &[(String, std::path::PathBuf)],
    dir: &Path,
) -> Result<(String, Sent)> {
    let bundle = dir.join("bundle.tar");
    let _guard = TempFileGuard(Some(bundle.clone()));
    litebin_common::image_layout::write_upload_bundle(artifacts, &bundle).context("failed to pack the layers")?;
    upload_payload(client, base, target, &bundle).await
}

/// For servers without bundle support: upload every planned artifact under the layer
/// token, then commit the image.
async fn upload_artifacts(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    artifacts: &[(String, std::path::PathBuf)],
) -> Result<(String, Sent)> {
    let bytes = artifacts.iter().map(|(_, path)| tar_size(path)).sum();
    crate::live::status(format!("Uploading {} {}", HumanBytes(bytes), mode_label(&target.mode)));
    let started = Instant::now();
    for (digest, path) in artifacts {
        chunked_upload(client, base, target, path, Scope::Blob(digest.as_str())).await?;
    }
    let transfer = started.elapsed();
    let (image_id, load) = commit(client, base, &target.token).await?;
    Ok((image_id, Sent { bytes, transfer, load }))
}

/// Result of a finished chunk loop: time spent sending, and what the commit returned
/// (no image id for a single artifact).
struct ChunkedOutcome {
    transfer: Duration,
    committed: (String, Option<CommitTimings>),
}

/// Attach the headers the server needs to match chunks of this payload.
fn payload_headers(request: reqwest::RequestBuilder, scope: Scope<'_>, total: u64) -> reqwest::RequestBuilder {
    let request = request.header(TOTAL_CHUNKS_HEADER, total);
    match scope {
        Scope::Payload(sha256) => request.header(PAYLOAD_HASH_HEADER, sha256),
        Scope::Blob(_) => request,
    }
}

/// Read the bytes of chunk `index` (0-based) from the file.
fn read_chunk(path: &Path, index: u64, chunk_size: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).with_context(|| format!("open tar file: {}", path.display()))?;
    let offset = index.checked_mul(chunk_size as u64).context("chunk offset overflow")?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(chunk_size);
    f.take(chunk_size as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The chunk loop. Talks to either master or agent (same protocol), for a whole payload
/// or one blob artifact. Sends the chunks the server does not have yet, each with a few
/// retries, then commits. Another run at the same payload picks up from the staged chunks.
async fn chunked_upload(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    path: &Path,
    scope: Scope<'_>,
) -> Result<ChunkedOutcome> {
    let file_size = std::fs::metadata(path)?.len();
    let chunk_size = usize::try_from(target.chunk_size).context("upload chunk size does not fit this platform")?;
    let total_chunks = file_size.div_ceil(chunk_size as u64);

    let started = Instant::now();
    // Asking costs as much as resending when there is only one chunk.
    let (received, mut server_knows_total) = if total_chunks > 1 {
        fetch_status(client, base, &target.token, scope, total_chunks).await.unwrap_or_default()
    } else {
        Default::default()
    };
    for index in 0..total_chunks {
        // The server learns the chunk count from a chunk, so at least one must go up.
        if received.contains(&index) && server_knows_total {
            continue;
        }
        post_chunk_with_retry(client, base, &target.token, scope, index, total_chunks, path, chunk_size).await?;
        server_knows_total = true;
    }
    let transfer = started.elapsed();

    let committed = match scope {
        Scope::Payload(_) => commit(client, base, &target.token).await?,
        Scope::Blob(_) => {
            commit_blob(client, base, &target.token, scope).await?;
            (String::new(), None)
        }
    };
    Ok(ChunkedOutcome { transfer, committed })
}

async fn fetch_status(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    scope: Scope<'_>,
    total: u64,
) -> Result<(HashSet<u64>, bool)> {
    let url = status_url_for(base, token, scope);
    let resp = payload_headers(client.get(&url), scope, total).send().await.context("status request failed")?;
    if !resp.status().is_success() {
        anyhow::bail!("status {} failed: {}", url, resp.status());
    }
    let v: serde_json::Value = resp.json().await.context("status response parse failed")?;
    let set = v["received"].as_array().map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect()).unwrap_or_default();
    let knows_total = v["total"].is_u64();
    Ok((set, knows_total))
}

/// POST one chunk with up to 3 automatic attempts.
#[allow(clippy::too_many_arguments)]
async fn post_chunk_with_retry(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    scope: Scope<'_>,
    index: u64,
    total: u64,
    tar_path: &Path,
    chunk_size: usize,
) -> Result<()> {
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3u8 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let chunk = read_chunk(tar_path, index, chunk_size)?;
        match post_chunk(client, base, token, scope, index, total, chunk).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("chunk {index} upload failed")))
}

#[allow(clippy::too_many_arguments)]
async fn post_chunk(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    scope: Scope<'_>,
    index: u64,
    total: u64,
    chunk: Vec<u8>,
) -> Result<()> {
    let url = chunk_url_for(base, token, scope, index);
    let resp = payload_headers(client.post(&url), scope, total)
        .header("Content-Type", "application/octet-stream")
        .body(chunk)
        .send()
        .await
        .with_context(|| format!("chunk {index} request failed"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("chunk {index} failed ({status}): {}", litebin_common::error::error_message(&body));
    }
    Ok(())
}

async fn commit(client: &reqwest::Client, base: &str, token: &str) -> Result<(String, Option<CommitTimings>)> {
    crate::live::status("Loading the image on the server");
    let url = commit_url(base, token);
    let resp = client.post(&url).send().await.context("commit request failed")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("commit failed ({status}): {}", v["error"].as_str().unwrap_or(&body));
    }
    let image_id = v["image_id"]
        .as_str()
        .with_context(|| format!("missing image_id in commit response (status {status}, body: {body})"))?;
    let timings = v.get("timings").and_then(|t| serde_json::from_value(t.clone()).ok());
    Ok((image_id.to_string(), timings))
}

/// Finalize one uploaded artifact (server verifies it and stores the blob).
async fn commit_blob(client: &reqwest::Client, base: &str, token: &str, scope: Scope<'_>) -> Result<()> {
    let url = commit_url_for(base, token, scope);
    let resp = client.post(&url).send().await.context("artifact commit request failed")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        anyhow::bail!("artifact commit failed ({status}): {}", v["error"].as_str().unwrap_or(&body));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_count_follows_the_number() {
        assert_eq!([0, 1, 2].map(layer_count), ["0 layers", "1 layer", "2 layers"]);
    }

    #[test]
    fn sent_describes_server_steps_only_when_reported() {
        let transfer = Duration::from_millis(1240);
        assert_eq!(Sent { bytes: 1, transfer, load: None }.describe(), None);

        let load = CommitTimings { unpack_ms: 12, export_ms: 2100, rebuild_ms: 400, load_ms: 2000 };
        assert_eq!(
            Sent { bytes: 1, transfer, load: Some(load) }.describe().unwrap(),
            "sent in 1.2s, loaded on the server in 4.5s (export 2.1s, rebuild 0.4s, load 2.0s)"
        );
        let load = CommitTimings { load_ms: 3000, ..Default::default() };
        assert_eq!(
            Sent { bytes: 1, transfer, load: Some(load) }.describe().unwrap(),
            "sent in 1.2s, loaded on the server in 3.0s"
        );
    }
}
