//! Resumable chunked image upload.
//!
//! The client asks the master for an upload target (`/images/upload-target`), then
//! chunks to `{base}/{token}/...`. For local/relay uploads the base is the master;
//! for direct uploads it is the agent's public URL with a pinned CA-trust client.
//! Each chunk retries automatically; a terminal failure offers a manual retry that
//! resumes from the server-confirmed chunk set — the image is never rebuilt.
//!
//! Incremental layer upload: when the build produced layer assets, the target
//! request carries the diffID list and the server answers with a plan of missing
//! artifacts. Only those are uploaded — via `…/blob/{digest}/chunk/…`, same token
//! and resume logic — then the image commit assembles and loads on the node. Any
//! failure or absent plan falls back to the whole-tar upload.

use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::HumanBytes;
use litebin_common::image_layout::UploadAssets;
use litebin_common::upload::{
    AGENT_UPLOAD_PREFIX, MASTER_UPLOAD_PREFIX, TOTAL_CHUNKS_HEADER, blob_chunk_url, blob_commit_url, blob_status_url,
    chunk_url, commit_url, status_url,
};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;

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
}

/// One chunked upload target: the whole tar or a single layer/config/manifest artifact.
#[derive(Clone, Copy)]
enum Scope<'a> {
    Tar,
    Blob(&'a str),
}

fn status_url_for(base: &str, token: &str, scope: Scope<'_>) -> String {
    match scope {
        Scope::Tar => status_url(base, token),
        Scope::Blob(digest) => blob_status_url(base, token, digest),
    }
}

fn commit_url_for(base: &str, token: &str, scope: Scope<'_>) -> String {
    match scope {
        Scope::Tar => commit_url(base, token),
        Scope::Blob(digest) => blob_commit_url(base, token, digest),
    }
}

fn chunk_url_for(base: &str, token: &str, scope: Scope<'_>, index: u64) -> String {
    match scope {
        Scope::Tar => chunk_url(base, token, index),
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

/// High-level entry: ask the master where to upload, build the right client for
/// that target, and run the chunked upload (layer-incremental when a plan comes back,
/// whole-tar otherwise).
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
    let target =
        auth::request_upload_target(client, server, project_id, image_id, node_id, mode.hint(), assets).await?;
    let (upload_client, base) = resolve_target_client(client, server, &target)?;

    // Incremental path: the server told us which artifacts the node lacks.
    if let (Some(plan), Some(assets)) = (&target.layers, assets) {
        if plan.image_present {
            if !ci_mode {
                println!("  🔍 Checking litebin master — all layers present");
                println!("  {} Image already on the target node — nothing to upload", "✓".green());
            }
            let resolved_id = plan.image_id.clone().unwrap_or_else(|| assets.image_id.clone());
            return Ok(UploadHandle { image_id: resolved_id, node_id: target.node_id.clone() });
        }
        let needed = plan.missing_layers.len();
        let total_layers = assets.layers.len();
        if needed == total_layers && total_layers > 0 {
            if !ci_mode {
                println!("  🔍 Checking litebin master — 0 of {total_layers} layers already there, sending full image");
            }
            let (gz_path, _guard) = ensure_full_tar_gz(tar_path)?;
            if !ci_mode {
                println!("  🗜️  Compressed full image — {}", HumanBytes(tar_size(&gz_path)));
                let label = match target.mode.as_str() {
                    "direct" => "direct to agent",
                    "relay" => "via master (relay)",
                    _ => "to master",
                };
                eprintln!("  {} Uploading {} ({})", "↑".dimmed(), label, gz_path.display());
            }
            let image_id =
                chunked_upload(&upload_client, &base, &target, &gz_path, ci_mode, Scope::Tar, !ci_mode).await?;
            if !ci_mode {
                println!("  {} Upload complete", "✓".green());
            }
            return Ok(UploadHandle { image_id, node_id: target.node_id.clone() });
        }
        if !ci_mode {
            println!(
                "  🔍 Checking litebin master — {} of {} layers already there, {} needed",
                total_layers.saturating_sub(needed),
                total_layers,
                needed
            );
        }
        let materialized = materialize_artifacts(assets, &plan.artifacts);
        if let Ok(ref files) = materialized {
            let total_bytes: u64 = files.iter().filter_map(|(_, p)| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
            if !ci_mode {
                if needed == 0 {
                    println!("  ⏭️  Skipping layers (0 needed)");
                    println!("  ↑  Updating image config + manifest ({})", HumanBytes(total_bytes));
                } else {
                    println!("  🗜️  Compressed required layers — {}", HumanBytes(total_bytes));
                    println!("  ↑  Uploading {needed} layers + config + manifest");
                }
            }
        }
        let incremental_result = match materialized {
            Ok(files) => upload_artifacts(&upload_client, &base, &target, &files, ci_mode).await,
            Err(e) => Err(e),
        };
        match incremental_result {
            Ok(resolved) => {
                if !ci_mode {
                    println!("  {} Upload complete", "✓".green());
                }
                return Ok(UploadHandle { image_id: resolved, node_id: target.node_id.clone() });
            }
            Err(e) => {
                if !ci_mode {
                    eprintln!("  {} incremental upload failed ({e}); falling back to full image upload", "!".yellow());
                }
                // Fresh plain target — the server mints a whole-tar session for it.
                let fresh =
                    auth::request_upload_target(client, server, project_id, image_id, node_id, mode.hint(), None)
                        .await?;
                let (upload_client, base) = resolve_target_client(client, server, &fresh)?;
                let (gz_path, _guard) = ensure_full_tar_gz(tar_path)?;
                if !ci_mode {
                    println!("  🗜️  Compressed full image — {}", HumanBytes(tar_size(&gz_path)));
                    println!("  ↑  Uploading full image");
                }
                let resolved =
                    chunked_upload(&upload_client, &base, &fresh, &gz_path, ci_mode, Scope::Tar, !ci_mode).await?;
                if !ci_mode {
                    println!("  {} Upload complete", "✓".green());
                }
                return Ok(UploadHandle { image_id: resolved, node_id: fresh.node_id.clone() });
            }
        }
    }

    if !ci_mode {
        println!("  🔍 Checking litebin master — layer data unavailable, sending full image");
    }
    let (gz_path, _guard) = ensure_full_tar_gz(tar_path)?;
    if !ci_mode {
        println!("  🗜️  Compressed full image — {}", HumanBytes(tar_size(&gz_path)));
        let label = match target.mode.as_str() {
            "direct" => "direct to agent",
            "relay" => "via master (relay)",
            _ => "to master",
        };
        eprintln!("  {} Uploading {} ({})", "↑".dimmed(), label, gz_path.display());
    }

    let image_id = chunked_upload(&upload_client, &base, &target, &gz_path, ci_mode, Scope::Tar, !ci_mode).await?;
    if !ci_mode {
        println!("  {} Upload complete", "✓".green());
    }
    Ok(UploadHandle { image_id, node_id: target.node_id.clone() })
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

/// Return a gzip-compressed path for `tar_path`, compressing lazily if needed.
fn ensure_full_tar_gz(tar_path: &Path) -> Result<(std::path::PathBuf, TempFileGuard)> {
    if tar_path.extension().and_then(|e| e.to_str()) == Some("gz") {
        return Ok((tar_path.to_path_buf(), TempFileGuard(None)));
    }
    let gz_name = format!("{}.gz", tar_path.file_name().unwrap_or_default().to_string_lossy());
    let gz_path = tar_path.with_file_name(gz_name);
    litebin_common::image_layout::gzip_file(tar_path, &gz_path)
        .with_context(|| format!("failed to compress image tar: {}", tar_path.display()))?;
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

/// Upload every planned artifact under the layer token, then commit the image.
async fn upload_artifacts(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    artifacts: &[(String, std::path::PathBuf)],
    ci_mode: bool,
) -> Result<String> {
    for (digest, path) in artifacts {
        chunked_upload(client, base, target, path, ci_mode, Scope::Blob(digest.as_str()), true).await?;
    }
    commit(client, base, &target.token).await
}

/// Read the bytes of chunk `index` (0-based) from the file.
fn read_chunk(path: &Path, index: u64, chunk_size: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).with_context(|| format!("open tar file: {}", path.display()))?;
    let offset = index.checked_mul(chunk_size as u64).context("chunk offset overflow")?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; chunk_size];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// The chunk loop. Talks to either master or agent (same protocol), for the whole
/// tar or one blob artifact. Resumes from the server-confirmed chunk set; per-chunk
/// auto-retry; terminal failure offers a manual retry that resumes (silent scope
/// uploads return the error instead — the caller falls back to the full tar).
async fn chunked_upload(
    client: &reqwest::Client,
    base: &str,
    target: &UploadTarget,
    tar_path: &Path,
    ci_mode: bool,
    scope: Scope<'_>,
    silent: bool,
) -> Result<String> {
    use indicatif::{ProgressBar, ProgressStyle};

    let interactive = !ci_mode && !silent;
    let file_size = std::fs::metadata(tar_path)?.len();
    let chunk_size = usize::try_from(target.chunk_size).context("upload chunk size does not fit this platform")?;
    let total_chunks = file_size.div_ceil(chunk_size as u64);

    let pb = if interactive {
        let pb = ProgressBar::new(file_size);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("  {spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("=>-"),
        );
        pb.set_message("Uploading");
        Some(pb)
    } else {
        None
    };

    loop {
        // Seed the bar from the server-confirmed received set (never falsely 0).
        let (received, server_knows_total) = fetch_status(client, base, &target.token, scope).await.unwrap_or_default();
        let mut received_bytes: u64 = received.iter().map(|&i| chunk_bytes(i, chunk_size, file_size)).sum();
        if let Some(pb) = &pb {
            pb.set_position(received_bytes);
        }

        let mut last_err: Option<anyhow::Error> = None;
        let mut sent_any = server_knows_total;

        for index in 0..total_chunks {
            if received.contains(&index) && sent_any {
                continue;
            }
            sent_any = true;
            match post_chunk_with_retry(client, base, &target.token, scope, index, total_chunks, tar_path, chunk_size)
                .await
            {
                Ok(n) => {
                    received_bytes = received_bytes.saturating_add(n).min(file_size);
                    if let Some(pb) = &pb {
                        pb.set_position(received_bytes);
                    }
                }
                Err(e) => {
                    if interactive {
                        eprintln!("  {} chunk {} failed: {}", "!".yellow(), index, e);
                    }
                    last_err = Some(e);
                    break;
                }
            }
        }

        if last_err.is_none() {
            let committed = match scope {
                Scope::Tar => commit(client, base, &target.token).await,
                Scope::Blob(_) => commit_blob(client, base, &target.token, scope).await.map(|()| String::new()),
            };
            match committed {
                Ok(image_id) => {
                    if let Some(pb) = &pb {
                        pb.finish_and_clear();
                    }
                    return Ok(image_id);
                }
                Err(e) => last_err = Some(e),
            }
        }

        // Terminal failure → manual retry (resume from confirmed chunks, no rebuild).
        let err_msg = last_err.as_ref().map(|e| e.to_string()).unwrap_or_else(|| "unknown error".to_string());
        let at_bytes = received_bytes;

        if !interactive {
            if let Some(pb) = &pb {
                pb.finish_and_clear();
            }
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("upload failed")));
        }

        if let Some(pb) = &pb {
            pb.set_message(format!("failed at {}", HumanBytes(at_bytes)));
        }
        let retry = {
            let prompt_msg = format!(
                "Upload failed at {} ({}). Retry from the last received chunk? (the image won't be rebuilt)",
                HumanBytes(at_bytes),
                err_msg
            );
            let pb_ref = &pb;
            match pb_ref {
                Some(pb) => pb.suspend(|| dialoguer::Confirm::new().with_prompt(prompt_msg).default(true).interact()),
                None => dialoguer::Confirm::new().with_prompt(prompt_msg).default(true).interact(),
            }
            .map_err(|e| anyhow::anyhow!("failed to read retry response: {}", e))?
        };
        if !retry {
            if let Some(pb) = &pb {
                pb.finish_and_clear();
            }
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("upload failed")));
        }
        if let Some(pb) = &pb {
            pb.set_message("Uploading");
        }
    }
}

/// Byte length of chunk `index`, accounting for the (shorter) final chunk.
fn chunk_bytes(index: u64, chunk_size: usize, file_size: u64) -> u64 {
    let start = index * chunk_size as u64;
    if start >= file_size {
        return 0;
    }
    std::cmp::min(chunk_size as u64, file_size - start)
}

async fn fetch_status(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    scope: Scope<'_>,
) -> Result<(HashSet<u64>, bool)> {
    let url = status_url_for(base, token, scope);
    let resp = client.get(&url).send().await.context("status request failed")?;
    if !resp.status().is_success() {
        anyhow::bail!("status {} failed: {}", url, resp.status());
    }
    let v: serde_json::Value = resp.json().await.context("status response parse failed")?;
    let set = v["received"].as_array().map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect()).unwrap_or_default();
    let knows_total = v["total"].is_u64();
    Ok((set, knows_total))
}

/// POST one chunk with up to 3 automatic attempts. Returns the byte count on success.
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
) -> Result<u64> {
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3u8 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let chunk = read_chunk(tar_path, index, chunk_size)?;
        let n = chunk.len() as u64;
        match post_chunk(client, base, token, scope, index, total, chunk).await {
            Ok(()) => return Ok(n),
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
    let resp = client
        .post(&url)
        .header("Content-Type", "application/octet-stream")
        .header(TOTAL_CHUNKS_HEADER, total)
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

async fn commit(client: &reqwest::Client, base: &str, token: &str) -> Result<String> {
    let url = commit_url(base, token);
    let resp = client.post(&url).send().await.context("commit request failed")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("commit failed ({status}): {}", v["error"].as_str().unwrap_or(&body));
    }
    v["image_id"]
        .as_str()
        .map(|s| s.to_string())
        .with_context(|| format!("missing image_id in commit response (status {status}, body: {body})"))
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
