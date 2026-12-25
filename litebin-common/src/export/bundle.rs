//! Flat export archive (manifest v4): one gzip'd tar stream.
//!
//! Order: `manifest.json`, flat `project/`, `volumes/<slug>/` and `images/`
//! trees, then `manifest.footer.json` with per-tree hashes and sizes.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::manifest::{self, ExportFooter, ExportManifest};

pub const MANIFEST_ENTRY: &str = "manifest.json";

fn open_decoder(path: &Path) -> anyhow::Result<Box<dyn std::io::Read>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut head = [0u8; 2];
    let mut probe = std::io::BufReader::new(&file);
    let n = probe.read(&mut head)?;
    if n == 2 && head == [0x1f, 0x8b] {
        Ok(Box::new(flate2::read::GzDecoder::new(std::fs::File::open(path)?)))
    } else {
        Ok(Box::new(std::fs::File::open(path)?))
    }
}

/// Write a flat archive from a fully staged directory (`project/`, `volumes/`,
/// `images/`). Atomic: writes `<out>.part` then renames.
pub async fn write_flat_bundle(
    stage_dir: &Path,
    manifest_json: Vec<u8>,
    footer: ExportFooter,
    out_path: &Path,
) -> anyhow::Result<()> {
    let stage = stage_dir.to_path_buf();
    let out = out_path.to_path_buf();
    tokio::task::spawn_blocking(move || write_flat_blocking(&stage, &manifest_json, &footer, &out)).await?
}

/// Write a flat archive encrypted to an age recipient while streaming the tar.
pub async fn write_flat_bundle_encrypted(
    stage_dir: &Path,
    manifest_json: Vec<u8>,
    footer: ExportFooter,
    out_path: &Path,
    recipient: &str,
) -> anyhow::Result<()> {
    let stage = stage_dir.to_path_buf();
    let out = out_path.to_path_buf();
    let recipient = recipient.to_string();
    tokio::task::spawn_blocking(move || {
        write_flat_encrypted_blocking(&stage, &manifest_json, &footer, &out, &recipient)
    })
    .await?
}

fn write_flat_stream<W: Write>(out: W, stage: &Path, manifest_json: &[u8], footer: &ExportFooter) -> anyhow::Result<W> {
    let gz = flate2::write::GzEncoder::new(out, flate2::Compression::new(1));
    let mut builder = tar::Builder::new(gz);
    builder.sparse(false);
    builder.follow_symlinks(false);

    append_bytes(&mut builder, MANIFEST_ENTRY, manifest_json)?;
    for payload in &footer.payloads {
        let Some(dir_rel) = payload.dir.as_deref() else { continue };
        let source = stage.join(dir_rel);
        if !source.is_dir() {
            anyhow::bail!("missing staged payload directory: {dir_rel}");
        }
        append_tree(&mut builder, &source, dir_rel)?;
    }
    let footer_json = serde_json::to_vec(footer)?;
    append_bytes(&mut builder, manifest::FOOTER_ENTRY, &footer_json)?;
    builder.finish()?;
    let gz = builder.into_inner()?;
    let mut out = gz.finish()?;
    out.flush()?;
    Ok(out)
}

fn archive_part_path(out_path: &Path) -> PathBuf {
    let mut part = out_path.as_os_str().to_os_string();
    part.push(".part");
    PathBuf::from(part)
}

fn set_archive_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn write_flat_blocking(
    stage: &Path,
    manifest_json: &[u8],
    footer: &ExportFooter,
    out_path: &Path,
) -> anyhow::Result<()> {
    let part = archive_part_path(out_path);
    let file = std::fs::File::create(&part)?;
    let buf = std::io::BufWriter::with_capacity(1024 * 1024, file);
    let buf = write_flat_stream(buf, stage, manifest_json, footer)?;
    let file = buf.into_inner().map_err(|e| anyhow::anyhow!("finishing archive failed: {}", e.error()))?;
    file.sync_all()?;
    set_archive_permissions(&part);
    std::fs::rename(&part, out_path)?;
    Ok(())
}

fn write_flat_encrypted_blocking(
    stage: &Path,
    manifest_json: &[u8],
    footer: &ExportFooter,
    out_path: &Path,
    recipient: &str,
) -> anyhow::Result<()> {
    let part = archive_part_path(out_path);
    let mut child = std::process::Command::new("age")
        .args(["--encrypt", "-r", recipient, "-o"])
        .arg(&part)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawning age failed: {e}"))?;
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("age stdin unavailable");
    };
    let buf = std::io::BufWriter::with_capacity(1024 * 1024, stdin);
    let buf = match write_flat_stream(buf, stage, manifest_json, footer) {
        Ok(buf) => buf,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&part);
            return Err(err);
        }
    };
    drop(buf);
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(err) => {
            let _ = std::fs::remove_file(&part);
            return Err(err.into());
        }
    };
    if !output.status.success() {
        let _ = std::fs::remove_file(&part);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("age encryption failed: {}", stderr.trim());
    }
    set_archive_permissions(&part);
    std::fs::rename(&part, out_path)?;
    Ok(())
}

fn append_bytes(builder: &mut tar::Builder<impl Write>, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

fn append_tree(builder: &mut tar::Builder<impl Write>, dir: &Path, prefix: &str) -> anyhow::Result<()> {
    let mut entries = Vec::new();
    collect_entries(dir, Path::new(""), &mut entries)?;
    builder.append_dir(prefix, dir)?;
    for rel in entries {
        let source = dir.join(&rel);
        let archived = Path::new(prefix).join(&rel);
        builder.append_path_with_name(&source, archived)?;
    }
    Ok(())
}

fn collect_entries(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let mut names: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    names.sort();
    for name in names {
        let child_rel = rel.join(&name);
        let full = dir.join(&name);
        let meta = std::fs::symlink_metadata(&full)?;
        out.push(child_rel.clone());
        if meta.is_dir() {
            collect_entries(&full, &child_rel, out)?;
        }
    }
    Ok(())
}

// ── Reader ───────────────────────────────────────────────────────────────────

/// Read the header manifest without extracting the archive. The manifest is
/// the first entry in LiteBin bundles, so readers stop before payload data.
pub async fn read_manifest(path: &Path) -> anyhow::Result<ExportManifest> {
    Ok(read_manifest_with_bytes(path).await?.0)
}

/// Returns the parsed manifest and the raw first-entry bytes for hash checks.
pub async fn read_manifest_with_bytes(path: &Path) -> anyhow::Result<(ExportManifest, Vec<u8>)> {
    let p = path.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        use std::io::Read;
        let reader = open_decoder(&p)?;
        let mut archive = tar::Archive::new(reader);
        let mut entries = archive.entries()?;
        let Some(entry) = entries.next() else {
            anyhow::bail!("no {MANIFEST_ENTRY} entry — not a LiteBin export archive");
        };
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().trim_start_matches("./").to_string();
        if path == MANIFEST_ENTRY {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(buf);
        }
        anyhow::bail!("manifest must be the first archive entry — not a LiteBin export archive")
    })
    .await??;
    let manifest: ExportManifest =
        serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("manifest parse failed: {e}"))?;
    if manifest.format != manifest::MANIFEST_FORMAT {
        anyhow::bail!("unsupported archive format '{}'", manifest.format);
    }
    Ok((manifest, bytes))
}

/// Extract a flat archive into `dest` and verify its footer hashes.
pub async fn extract_flat_bundle(path: &Path, dest: &Path) -> anyhow::Result<(ExportManifest, ExportFooter)> {
    let p = path.to_path_buf();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || extract_flat_blocking(&p, &dest)).await?
}

fn extract_flat_blocking(path: &Path, dest: &Path) -> anyhow::Result<(ExportManifest, ExportFooter)> {
    use std::io::Read;
    std::fs::create_dir_all(dest)?;
    let reader = open_decoder(path)?;
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut footer_bytes: Option<Vec<u8>> = None;
    for entry in tar::Archive::new(reader).entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();
        let normalized = raw.trim_start_matches("./").to_string();
        if normalized == MANIFEST_ENTRY {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            manifest_bytes = Some(buf);
            continue;
        }
        if normalized == manifest::FOOTER_ENTRY {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            footer_bytes = Some(buf);
            continue;
        }
        let unpacked = entry.unpack_in(dest)?;
        if !unpacked {
            anyhow::bail!("archive entry escapes extraction directory: {raw}");
        }
        #[cfg(unix)]
        if let Some((uid, gid)) = super::tree::header_owner(entry.header()) {
            let _ = std::os::unix::fs::chown(dest.join(&normalized), Some(uid), Some(gid));
        }
    }
    let manifest_bytes = manifest_bytes.ok_or_else(|| anyhow::anyhow!("archive has no {MANIFEST_ENTRY}"))?;
    let footer_bytes = footer_bytes.ok_or_else(|| anyhow::anyhow!("archive has no {}", manifest::FOOTER_ENTRY))?;
    let manifest: ExportManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.format != manifest::MANIFEST_FORMAT {
        anyhow::bail!("unsupported archive format '{}'", manifest.format);
    }
    let footer: ExportFooter = serde_json::from_slice(&footer_bytes)?;
    if footer.format != manifest::MANIFEST_FORMAT || footer.version != manifest.version {
        anyhow::bail!("archive footer does not match manifest");
    }
    if !footer.payloads.iter().any(|p| p.kind == "project") {
        anyhow::bail!("archive footer has no project payload");
    }
    for payload in &footer.payloads {
        let dir = payload
            .dir
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("footer payload '{}' has no directory", payload.name))?;
        let root = dest.join(dir);
        let (hash, size) = super::tree::tree_hash(&root)?;
        if hash != payload.sha256 || size != payload.size_bytes {
            anyhow::bail!(
                "archive payload '{}' failed integrity check (expected {}, got {})",
                payload.name,
                payload.sha256,
                hash
            );
        }
    }
    Ok((manifest, footer))
}

#[cfg(test)]
mod tests {
    use super::manifest::ExportPayload;
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "l8b-flat-bundle-{:x}{:x}",
            rand::random::<u64>(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn flat_bundle_round_trips_manifest_footer_and_trees() {
        let dir = tmp();
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("project/sub")).unwrap();
        std::fs::write(stage.join("project/compose.yaml"), b"services: {}\n").unwrap();
        std::fs::write(stage.join("project/sub/.env"), b"SECRET=1").unwrap();
        std::fs::create_dir_all(stage.join("volumes/data")).unwrap();
        std::fs::write(stage.join("volumes/data/db.bin"), b"rows").unwrap();
        let (ph, ps) = crate::export::tree::tree_hash(&stage.join("project")).unwrap();
        let (vh, vs) = crate::export::tree::tree_hash(&stage.join("volumes/data")).unwrap();

        let manifest = serde_json::to_vec(&serde_json::json!({
            "format": manifest::MANIFEST_FORMAT,
            "version": manifest::MANIFEST_VERSION,
            "created_at": 1,
            "source": { "master_version": "t", "node_id": "local", "architecture": null },
            "project": {
                "id": "app", "name": null, "description": null, "is_background": false,
                "image": null, "internal_port": null, "cmd": null, "memory_limit_mb": null,
                "cpu_limit": null, "auto_stop_enabled": true, "auto_stop_timeout_mins": 15,
                "auto_start_enabled": false, "allow_raw_ports": false, "allow_docker_access": false,
                "volumes": null, "deploy_type": "compose"
            },
            "services": [],
            "volumes": [],
            "images": [],
            "flags": { "include_env": true, "include_volumes": true, "include_images": true }
        }))
        .unwrap();
        let footer = ExportFooter {
            format: manifest::MANIFEST_FORMAT.into(),
            version: manifest::MANIFEST_VERSION,
            payloads: vec![
                ExportPayload {
                    name: "project".into(),
                    kind: "project".into(),
                    dir: Some("project".into()),
                    sha256: ph.clone(),
                    size_bytes: ps,
                },
                ExportPayload {
                    name: "volumes/data".into(),
                    kind: "volume".into(),
                    dir: Some("volumes/data".into()),
                    sha256: vh,
                    size_bytes: vs,
                },
            ],
        };
        let out = dir.join("app.l8b.tar.gz");
        write_flat_bundle(&stage, manifest, footer, &out).await.unwrap();

        let parsed = read_manifest(&out).await.unwrap();
        assert_eq!(parsed.version, manifest::MANIFEST_VERSION);
        let extracted = dir.join("out");
        let (_, footer_back) = extract_flat_bundle(&out, &extracted).await.unwrap();
        assert_eq!(footer_back.payloads.len(), 2);
        assert_eq!(std::fs::read(extracted.join("project/sub/.env")).unwrap(), b"SECRET=1");
        assert_eq!(std::fs::read(extracted.join("volumes/data/db.bin")).unwrap(), b"rows");

        // Corrupt a tree after extraction: the next extract must fail verification.
        std::fs::write(extracted.join("project/compose.yaml"), b"tampered").unwrap();
        let (ph2, _) = crate::export::tree::tree_hash(&extracted.join("project")).unwrap();
        assert_ne!(ph, ph2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn read_manifest_bails_before_scanning_payloads() {
        let dir = tmp();
        let path = dir.join("wrong-order.l8b.tar.gz");
        let file = std::fs::File::create(&path).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::new(1));
        let mut builder = tar::Builder::new(gz);
        let payload = vec![b'x'; 1024 * 1024];
        append_bytes(&mut builder, "not-the-manifest.bin", &payload).unwrap();
        append_bytes(&mut builder, MANIFEST_ENTRY, b"{}".as_slice()).unwrap();
        let gz = builder.into_inner().unwrap();
        gz.finish().unwrap();

        let error = read_manifest(&path).await.unwrap_err().to_string();
        assert!(error.contains("manifest must be the first archive entry"), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
