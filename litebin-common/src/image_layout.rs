//! OCI image layout helpers shared by the orchestrator, the agent and the CLI:
//! split `docker save` archives into content-addressed blobs, assemble loadable
//! tars back out of a blob store, and prepare per-layer upload assets.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const OCI_LAYOUT_FILE: &str = "oci-layout";
pub const OCI_INDEX_FILE: &str = "index.json";
pub const OCI_MANIFEST_FILE: &str = "manifest.json";
pub const OCI_BLOBS_DIR: &str = "blobs/sha256";

const OCI_LAYOUT_JSON: &str = r#"{"imageLayoutVersion":"1.0.0"}"#;
const MEDIA_TYPE_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MEDIA_TYPE_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const MEDIA_TYPE_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const MEDIA_TYPE_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
const MEDIA_TYPE_LAYER_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageIndex {
    pub schema_version: i32,
    pub media_type: String,
    #[serde(default)]
    pub manifests: Vec<Descriptor>,
}

impl ImageIndex {
    pub fn new() -> Self {
        Self { schema_version: 2, media_type: MEDIA_TYPE_INDEX.to_string(), manifests: Vec::new() }
    }
}

impl Default for ImageIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageManifest {
    pub schema_version: i32,
    pub media_type: String,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

#[derive(Debug, Deserialize)]
struct DockerSaveEntry {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "Layers", default)]
    layers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ImageConfig {
    rootfs: ImageRootFs,
}

#[derive(Debug, Deserialize)]
struct ImageRootFs {
    #[serde(rename = "diff_ids", default)]
    diff_ids: Vec<String>,
}

/// One captured image: blobs are in the store; this is what the export manifest needs.
#[derive(Debug, Clone)]
pub struct CapturedImage {
    pub image_ref: String,
    pub config_digest: String,
    pub manifest_digest: String,
    pub manifest_size: u64,
    /// Ordered diffIDs, bottom → top.
    pub layers: Vec<String>,
}

fn unique_suffix() -> String {
    format!("{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>())
}

fn hex_sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Create the layout scaffolding (`oci-layout`, empty `index.json`) when absent.
pub fn ensure_layout(images_root: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(images_root.join(OCI_BLOBS_DIR))?;
    std::fs::write(images_root.join(OCI_LAYOUT_FILE), OCI_LAYOUT_JSON)?;
    if !images_root.join(OCI_INDEX_FILE).exists() {
        write_index(images_root, &ImageIndex::new())?;
    }
    Ok(())
}

pub fn read_index(images_root: &Path) -> ImageIndex {
    std::fs::read(images_root.join(OCI_INDEX_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn write_index(images_root: &Path, index: &ImageIndex) -> anyhow::Result<()> {
    std::fs::write(images_root.join(OCI_INDEX_FILE), serde_json::to_vec(index)?)?;
    Ok(())
}

fn add_to_index(images_root: &Path, captured: &CapturedImage) -> anyhow::Result<()> {
    let mut index = read_index(images_root);
    let descriptor = Descriptor {
        media_type: MEDIA_TYPE_MANIFEST.to_string(),
        digest: captured.manifest_digest.clone(),
        size: captured.manifest_size,
        annotations: BTreeMap::new(),
    };
    index.manifests.retain(|m| m.digest != descriptor.digest);
    index.manifests.push(descriptor);
    write_index(images_root, &index)
}

/// Split a `docker save` archive (OCI-layout or legacy format) into the blob store.
/// Blobs already present are kept — shared layers are stored once.
pub fn capture_image_sync(save_tar: &Path, image_ref: &str, images_root: &Path) -> anyhow::Result<CapturedImage> {
    ensure_layout(images_root)?;
    let blobs = images_root.join(OCI_BLOBS_DIR);

    let manifest_bytes = read_tar_member(save_tar, OCI_MANIFEST_FILE)?
        .ok_or_else(|| anyhow::anyhow!("docker save archive has no {OCI_MANIFEST_FILE}"))?;
    let entries: Vec<DockerSaveEntry> = serde_json::from_slice(&manifest_bytes)?;
    let entry = entries.into_iter().next().ok_or_else(|| anyhow::anyhow!("empty {OCI_MANIFEST_FILE}"))?;

    let config_bytes = read_tar_member(save_tar, &entry.config)?
        .ok_or_else(|| anyhow::anyhow!("docker save archive is missing config member '{}'", entry.config))?;
    let config_hex = hex_sha256(&config_bytes);
    let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
    write_blob(&blobs, &config_hex, &config_bytes)?;
    if config.rootfs.diff_ids.len() != entry.layers.len() {
        anyhow::bail!(
            "config lists {} diffIDs but the archive has {} layers",
            config.rootfs.diff_ids.len(),
            entry.layers.len()
        );
    }

    let mut layers = Vec::with_capacity(entry.layers.len());
    for (i, member) in entry.layers.iter().enumerate() {
        let (blob_hex, size, gzip) = copy_tar_member_to_blob(save_tar, member, &blobs)?;
        let diff_id = &config.rootfs.diff_ids[i];
        let diff_hex = diff_id.strip_prefix("sha256:").unwrap_or(diff_id);
        if !gzip && blob_hex != diff_hex {
            anyhow::bail!("layer '{member}' digest {blob_hex} does not match diffID {diff_hex}");
        }
        let media_type = if gzip { MEDIA_TYPE_LAYER_TAR_GZIP } else { MEDIA_TYPE_LAYER_TAR };
        layers.push(Descriptor {
            media_type: media_type.to_string(),
            digest: format!("sha256:{blob_hex}"),
            size,
            annotations: BTreeMap::new(),
        });
    }

    let manifest = ImageManifest {
        schema_version: 2,
        media_type: MEDIA_TYPE_MANIFEST.to_string(),
        config: Descriptor {
            media_type: MEDIA_TYPE_CONFIG.to_string(),
            digest: format!("sha256:{config_hex}"),
            size: config_bytes.len() as u64,
            annotations: BTreeMap::new(),
        },
        layers,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_hex = hex_sha256(&manifest_bytes);
    write_blob(&blobs, &manifest_hex, &manifest_bytes)?;

    let captured = CapturedImage {
        image_ref: image_ref.to_string(),
        config_digest: format!("sha256:{config_hex}"),
        manifest_digest: format!("sha256:{manifest_hex}"),
        manifest_size: manifest_bytes.len() as u64,
        layers: config.rootfs.diff_ids,
    };
    add_to_index(images_root, &captured)?;
    Ok(captured)
}

/// Pack one stored image as a `docker load`-able bundle entry tar (OCI layout files +
/// docker-compat `manifest.json`), holding only that image's blobs.
pub fn write_image_bundle_tar(images_root: &Path, manifest_digest: &str, out_path: &Path) -> anyhow::Result<()> {
    let blobs = images_root.join(OCI_BLOBS_DIR);
    let manifest_hex = manifest_digest
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow::anyhow!("manifest digest '{manifest_digest}' is not sha256"))?;
    let manifest_bytes = std::fs::read(blobs.join(manifest_hex))?;
    let manifest: ImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_hex =
        manifest.config.digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("config digest is not sha256"))?;
    let mut layer_hexes = Vec::with_capacity(manifest.layers.len());
    for layer in &manifest.layers {
        let hex = layer
            .digest
            .strip_prefix("sha256:")
            .ok_or_else(|| anyhow::anyhow!("layer digest '{}' is not sha256", layer.digest))?;
        layer_hexes.push(hex.to_string());
    }

    let index = ImageIndex {
        schema_version: 2,
        media_type: MEDIA_TYPE_INDEX.to_string(),
        manifests: vec![Descriptor {
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            digest: manifest_digest.to_string(),
            size: manifest_bytes.len() as u64,
            annotations: BTreeMap::new(),
        }],
    };
    let docker_manifest = docker_compat_manifest(&manifest);

    let mut builder = tar::Builder::new(std::fs::File::create(out_path)?);
    append_bytes(&mut builder, OCI_LAYOUT_FILE, OCI_LAYOUT_JSON.as_bytes())?;
    append_bytes(&mut builder, OCI_INDEX_FILE, &serde_json::to_vec(&index)?)?;
    append_bytes(&mut builder, OCI_MANIFEST_FILE, &serde_json::to_vec(&docker_manifest)?)?;
    append_blob(&mut builder, &blobs, manifest_hex)?;
    append_blob(&mut builder, &blobs, config_hex)?;
    for hex in &layer_hexes {
        append_blob(&mut builder, &blobs, hex)?;
    }
    builder.finish()?;
    Ok(())
}

/// Build a `docker load`-able tar from `blobs_dir` (either an OCI layout root or a flat
/// blobstore) holding the config, OCI manifest, and available layer blobs. Callers
/// targeting `docker load` hydrate any cached layers from the node's Docker store first.
pub fn write_partial_image_tar(blobs_dir: &Path, manifest_digest: &str, out_path: &Path) -> anyhow::Result<()> {
    let oci_blobs = blobs_dir.join(OCI_BLOBS_DIR);
    let blobs = if oci_blobs.is_dir() { oci_blobs } else { blobs_dir.to_path_buf() };
    let manifest_hex = manifest_digest
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow::anyhow!("manifest digest '{manifest_digest}' is not sha256"))?;
    let manifest_bytes = std::fs::read(blobs.join(manifest_hex))?;
    let manifest: ImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_hex =
        manifest.config.digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("config digest is not sha256"))?;
    let index = ImageIndex {
        schema_version: 2,
        media_type: MEDIA_TYPE_INDEX.to_string(),
        manifests: vec![Descriptor {
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            digest: manifest_digest.to_string(),
            size: manifest_bytes.len() as u64,
            annotations: BTreeMap::new(),
        }],
    };
    let docker_manifest = docker_compat_manifest(&manifest);

    let mut builder = tar::Builder::new(std::fs::File::create(out_path)?);
    append_bytes(&mut builder, OCI_LAYOUT_FILE, OCI_LAYOUT_JSON.as_bytes())?;
    append_bytes(&mut builder, OCI_INDEX_FILE, &serde_json::to_vec(&index)?)?;
    append_bytes(&mut builder, OCI_MANIFEST_FILE, &serde_json::to_vec(&docker_manifest)?)?;
    append_blob(&mut builder, &blobs, manifest_hex)?;
    append_blob(&mut builder, &blobs, config_hex)?;
    for layer in &manifest.layers {
        let Some(hex) = layer.digest.strip_prefix("sha256:") else { continue };
        if blobs.join(hex).exists() {
            append_blob(&mut builder, &blobs, hex)?;
        }
    }
    builder.finish()?;
    Ok(())
}

fn docker_compat_manifest(manifest: &ImageManifest) -> serde_json::Value {
    let config_path = manifest
        .config
        .digest
        .strip_prefix("sha256:")
        .map(|h| format!("{OCI_BLOBS_DIR}/{h}"))
        .unwrap_or_else(|| format!("{OCI_BLOBS_DIR}/{}", manifest.config.digest));
    let layers: Vec<String> = manifest
        .layers
        .iter()
        .map(|l| match l.digest.strip_prefix("sha256:") {
            Some(h) => format!("{OCI_BLOBS_DIR}/{h}"),
            None => format!("{OCI_BLOBS_DIR}/{}", l.digest),
        })
        .collect();
    serde_json::json!([{ "Config": config_path, "RepoTags": serde_json::Value::Null, "Layers": layers }])
}

fn append_bytes(builder: &mut tar::Builder<std::fs::File>, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

fn append_blob(builder: &mut tar::Builder<std::fs::File>, blobs: &Path, hex: &str) -> anyhow::Result<()> {
    let src = blobs.join(hex);
    let archived = format!("{OCI_BLOBS_DIR}/{hex}");
    builder.append_path_with_name(&src, &archived)?;
    Ok(())
}

fn write_blob(blobs: &Path, hex: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let fin = blobs.join(hex);
    if fin.exists() {
        return Ok(());
    }
    let tmp = blobs.join(format!(".tmp-{}", unique_suffix()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &fin)?;
    Ok(())
}

fn read_tar_member(tar_path: &Path, wanted: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let want = wanted.strip_prefix("./").unwrap_or(wanted);
    let mut archive = tar::Archive::new(std::fs::File::open(tar_path)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let raw = path.to_string_lossy();
        let norm = raw.strip_prefix("./").unwrap_or(&raw);
        if norm == want {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(Some(buf));
        }
    }
    Ok(None)
}

/// Stream one tar member into the blob store under the digest of its bytes.
/// Returns `(hex digest, size, looks gzip-compressed)`.
fn copy_tar_member_to_blob(tar_path: &Path, member: &str, blobs: &Path) -> anyhow::Result<(String, u64, bool)> {
    let want = member.strip_prefix("./").unwrap_or(member);
    let mut archive = tar::Archive::new(std::fs::File::open(tar_path)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let raw = path.to_string_lossy();
        let norm = raw.strip_prefix("./").unwrap_or(&raw);
        if norm != want {
            continue;
        }
        let tmp = blobs.join(format!(".tmp-{}", unique_suffix()));
        let mut out = std::fs::File::create(&tmp)?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut gzip = false;
        let mut first = true;
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if first {
                gzip = n >= 2 && buf[0] == 0x1f && buf[1] == 0x8b;
                first = false;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            size += n as u64;
        }
        drop(out);
        let hex = hex::encode(hasher.finalize());
        let fin = blobs.join(&hex);
        if fin.exists() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            std::fs::rename(&tmp, &fin)?;
        }
        return Ok((hex, size, gzip));
    }
    anyhow::bail!("docker save archive is missing member '{member}'")
}

/// Return any layer `diffID`s from `config_digest` that are not yet present in `blobstore`.
pub fn missing_layer_diff_ids(blobstore: &Path, config_digest: &str) -> anyhow::Result<Vec<String>> {
    let config_hex =
        config_digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("config digest is not sha256"))?;
    let bytes = std::fs::read(blobstore.join(config_hex))?;
    let config: ImageConfig = serde_json::from_slice(&bytes)?;
    Ok(config
        .rootfs
        .diff_ids
        .into_iter()
        .filter(|id| id.strip_prefix("sha256:").is_some_and(|hex| !blobstore.join(hex).exists()))
        .collect())
}

/// Extract the requested layer `diffID`s from a `docker save` tar into `blobstore/<diff_hex>`,
/// decompressing gzipped layers so each stored blob matches its `diffID`.
pub fn extract_layers_from_save_tar(
    save_tar: &Path,
    needed_diff_ids: &std::collections::HashSet<String>,
    blobstore: &Path,
) -> anyhow::Result<()> {
    if needed_diff_ids.is_empty() {
        return Ok(());
    }
    let manifest_bytes = read_tar_member(save_tar, OCI_MANIFEST_FILE)?
        .ok_or_else(|| anyhow::anyhow!("docker save archive has no {OCI_MANIFEST_FILE}"))?;
    let entries: Vec<DockerSaveEntry> = serde_json::from_slice(&manifest_bytes)?;
    let entry = entries.into_iter().next().ok_or_else(|| anyhow::anyhow!("empty {OCI_MANIFEST_FILE}"))?;
    let config_bytes = read_tar_member(save_tar, &entry.config)?
        .ok_or_else(|| anyhow::anyhow!("docker save archive is missing config member '{}'", entry.config))?;
    let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
    if config.rootfs.diff_ids.len() != entry.layers.len() {
        anyhow::bail!(
            "config lists {} diffIDs but the archive has {} layers",
            config.rootfs.diff_ids.len(),
            entry.layers.len()
        );
    }

    let mut member_to_diff: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (i, diff_id) in config.rootfs.diff_ids.iter().enumerate() {
        if needed_diff_ids.contains(diff_id)
            && let Some(hex) = diff_id.strip_prefix("sha256:")
        {
            let norm = entry.layers[i].strip_prefix("./").unwrap_or(&entry.layers[i]).to_string();
            member_to_diff.insert(norm, hex.to_string());
        }
    }
    if member_to_diff.is_empty() {
        return Ok(());
    }

    std::fs::create_dir_all(blobstore)?;
    let mut archive = tar::Archive::new(std::fs::File::open(save_tar)?);
    for entry_res in archive.entries()? {
        let mut tar_entry = entry_res?;
        let path = tar_entry.path()?.into_owned();
        let raw = path.to_string_lossy();
        let norm = raw.strip_prefix("./").unwrap_or(&raw);
        let Some(diff_hex) = member_to_diff.get(norm) else {
            continue;
        };
        let fin = blobstore.join(diff_hex);
        if fin.exists() {
            continue;
        }
        let tmp = blobstore.join(format!(".tmp-{}", unique_suffix()));
        let mut head = [0u8; 2];
        let head_n = tar_entry.read(&mut head)?;
        let is_gzip = head_n >= 2 && head[0] == 0x1f && head[1] == 0x8b;
        let chained = std::io::Read::chain(std::io::Cursor::new(&head[..head_n]), tar_entry);
        let copy_res = (|| -> anyhow::Result<String> {
            let mut out = std::fs::File::create(&tmp)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 128 * 1024];
            if is_gzip {
                let mut dec = flate2::read::GzDecoder::new(chained);
                loop {
                    let n = dec.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                }
            } else {
                let mut r = chained;
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                }
            }
            Ok(hex::encode(hasher.finalize()))
        })();
        match copy_res {
            Ok(got) if got == *diff_hex => {
                std::fs::rename(&tmp, &fin)?;
            }
            Ok(got) => {
                let _ = std::fs::remove_file(&tmp);
                anyhow::bail!("extracted layer digest mismatch: expected {diff_hex}, got {got}");
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Verified, gzip-normalized upload assets carved out of a built image.
#[derive(Debug, Clone)]
pub struct UploadAssets {
    /// Config digest — the image ID.
    pub image_id: String,
    pub manifest_digest: String,
    /// Ordered layer diffIDs, bottom → top.
    pub layers: Vec<String>,
    /// Raw config JSON blob (digest == `image_id`).
    pub config_path: PathBuf,
    /// Raw OCI manifest blob (digest == `manifest_digest`).
    pub manifest_path: PathBuf,
    /// diffID → gzip-compressed layer tar path.
    pub layer_gz: Vec<(String, PathBuf)>,
    /// Temp dir holding all the above; remove when done.
    pub dir: PathBuf,
}

impl UploadAssets {
    /// gzip file for a layer diffID, if known.
    pub fn layer_path(&self, diff_id: &str) -> Option<&PathBuf> {
        self.layer_gz.iter().find(|(d, _)| d == diff_id).map(|(_, p)| p)
    }

    /// Remove the temp dir holding the assets.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Carve a `docker save` archive into per-artifact upload files:
/// config + OCI manifest blobs as raw JSON, each layer gzip-compressed.
/// Fails (→ caller falls back to the full-tar upload) for unsupported layer encodings.
pub fn prepare_upload_assets(save_tar: &Path, out_dir: &Path) -> anyhow::Result<UploadAssets> {
    let layout = out_dir.join("layout");
    let layers_dir = out_dir.join("layers");
    std::fs::create_dir_all(&layers_dir)?;
    let captured = capture_image_sync(save_tar, "upload", &layout)?;
    let blobs = layout.join(OCI_BLOBS_DIR);

    let manifest_hex = captured
        .manifest_digest
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow::anyhow!("manifest digest is not sha256"))?;
    let config_hex =
        captured.config_digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("config digest is not sha256"))?;
    let manifest_bytes = std::fs::read(blobs.join(manifest_hex))?;
    let manifest: ImageManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.layers.len() != captured.layers.len() {
        anyhow::bail!("manifest layer count does not match config diffIDs");
    }

    let config_path = out_dir.join("config.json");
    let manifest_path = out_dir.join("manifest.json");
    std::fs::copy(blobs.join(config_hex), &config_path)?;
    std::fs::copy(blobs.join(manifest_hex), &manifest_path)?;

    let mut layer_gz = Vec::with_capacity(captured.layers.len());
    for (i, diff_id) in captured.layers.iter().enumerate() {
        let desc = &manifest.layers[i];
        let blob_hex =
            desc.digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("layer digest is not sha256"))?;
        let src = blobs.join(blob_hex);
        let hex = diff_id.strip_prefix("sha256:").unwrap_or(diff_id);
        let dest = layers_dir.join(format!("{hex}.tar.gz"));
        if desc.media_type == MEDIA_TYPE_LAYER_TAR && blob_hex == hex {
            gzip_file(&src, &dest)?;
        } else if desc.media_type == MEDIA_TYPE_LAYER_TAR_GZIP {
            std::fs::copy(&src, &dest)?;
        } else {
            anyhow::bail!("unsupported layer media type '{}'", desc.media_type);
        }
        layer_gz.push((diff_id.clone(), dest));
    }

    let _ = std::fs::remove_dir_all(&layout);
    Ok(UploadAssets {
        image_id: captured.config_digest,
        manifest_digest: captured.manifest_digest,
        layers: captured.layers,
        config_path,
        manifest_path,
        layer_gz,
        dir: out_dir.to_path_buf(),
    })
}

fn gzip_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let mut input = std::fs::File::open(src)?;
    let out = std::fs::File::create(dest)?;
    let mut encoder = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    Ok(())
}

/// Sequential reader over the chunk files of a staged upload (`{:08}` names).
struct ChunkReader {
    dir: PathBuf,
    index: u64,
    total: u64,
    current: Option<std::fs::File>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(file) = &mut self.current {
                let n = file.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.current = None;
                self.index += 1;
            }
            if self.index >= self.total {
                return Ok(0);
            }
            self.current = Some(std::fs::File::open(crate::upload::chunk_file(&self.dir, self.index))?);
        }
    }
}

/// Verify a staged artifact (chunk files `0..total` in `chunks_dir`) against `digest`
/// and store it in the blob store. `compressed` = the staged bytes are gzip; the digest
/// is over the decompressed bytes and the stored blob is decompressed.
pub fn verify_store_artifact_sync(
    chunks_dir: &Path,
    total: u64,
    digest: &str,
    compressed: bool,
    blobstore: &Path,
) -> anyhow::Result<()> {
    let expected = digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("digest '{digest}' is not sha256"))?;
    std::fs::create_dir_all(blobstore)?;
    let fin = blobstore.join(expected);
    if fin.exists() {
        return Ok(());
    }
    let tmp = blobstore.join(format!(".tmp-{}", unique_suffix()));
    let result = (|| -> anyhow::Result<String> {
        let reader = ChunkReader { dir: chunks_dir.to_path_buf(), index: 0, total, current: None };
        let mut out = std::fs::File::create(&tmp)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 128 * 1024];
        if compressed {
            let mut dec = flate2::read::GzDecoder::new(reader);
            loop {
                let n = dec.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
        } else {
            let mut reader = reader;
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
        }
        Ok(hex::encode(hasher.finalize()))
    })();
    match result {
        Ok(got) if got == expected => {
            std::fs::rename(&tmp, &fin)?;
            Ok(())
        }
        Ok(got) => {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("artifact digest mismatch: expected {expected}, got {got}")
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("l8b-oci-{}", unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn layer_tar(marker: &str) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(marker.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "file.txt", marker.as_bytes()).unwrap();
        builder.into_inner().unwrap()
    }

    fn config_json(diff_ids: &[String]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "rootfs": { "type": "layers", "diff_ids": diff_ids }
        }))
        .unwrap()
    }

    fn write_member(builder: &mut tar::Builder<std::fs::File>, name: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, data).unwrap();
    }

    /// Legacy `docker save` archive: `<id>/layer.tar` members, config `<hex>.json`.
    fn legacy_save_tar(path: &Path, layer_tars: &[Vec<u8>]) -> String {
        let diff_ids: Vec<String> = layer_tars.iter().map(|l| format!("sha256:{}", hex_sha256(l))).collect();
        let config = config_json(&diff_ids);
        let config_hex = hex_sha256(&config);
        let layer_paths: Vec<String> = (0..layer_tars.len()).map(|i| format!("layer{i}/layer.tar")).collect();
        let docker_manifest =
            serde_json::json!([{ "Config": format!("{config_hex}.json"), "RepoTags": null, "Layers": layer_paths }]);
        let mut builder = tar::Builder::new(std::fs::File::create(path).unwrap());
        write_member(&mut builder, "manifest.json", &serde_json::to_vec(&docker_manifest).unwrap());
        write_member(&mut builder, &format!("{config_hex}.json"), &config);
        for (i, layer) in layer_tars.iter().enumerate() {
            write_member(&mut builder, &format!("layer{i}/layer.tar"), layer);
        }
        builder.finish().unwrap();
        config_hex
    }

    /// OCI-layout save archive (Docker 25+): `blobs/sha256/<hex>` members.
    fn oci_save_tar(path: &Path, layer_tars: &[Vec<u8>]) -> String {
        let diff_ids: Vec<String> = layer_tars.iter().map(|l| format!("sha256:{}", hex_sha256(l))).collect();
        let config = config_json(&diff_ids);
        let config_hex = hex_sha256(&config);
        let layer_hexes: Vec<String> = layer_tars.iter().map(|l| hex_sha256(l)).collect();
        let layer_paths: Vec<String> = layer_hexes.iter().map(|h| format!("blobs/sha256/{h}")).collect();
        let docker_manifest = serde_json::json!([{ "Config": format!("blobs/sha256/{config_hex}"), "RepoTags": null, "Layers": layer_paths }]);
        let mut builder = tar::Builder::new(std::fs::File::create(path).unwrap());
        write_member(&mut builder, "manifest.json", &serde_json::to_vec(&docker_manifest).unwrap());
        write_member(&mut builder, &format!("blobs/sha256/{config_hex}"), &config);
        for (i, layer) in layer_tars.iter().enumerate() {
            write_member(&mut builder, &format!("blobs/sha256/{}", layer_hexes[i]), layer);
        }
        builder.finish().unwrap();
        config_hex
    }

    #[test]
    fn captures_legacy_save_and_dedupes_shared_layers() {
        let dir = tmp();
        let images = dir.join("images");
        let base = layer_tar("base");
        let app1 = layer_tar("app-one");
        let app2 = layer_tar("app-two");
        let expected_base = format!("sha256:{}", hex_sha256(&base));

        let save1 = dir.join("save1.tar");
        let cfg1 = legacy_save_tar(&save1, &[base.clone(), app1.clone()]);
        let cap1 = capture_image_sync(&save1, "sha256:img1", &images).unwrap();
        assert!(images.join(OCI_BLOBS_DIR).join(&cfg1).exists(), "config blob stored under its digest");
        assert_eq!(cap1.layers, vec![expected_base.clone(), format!("sha256:{}", hex_sha256(&app1))]);

        let save2 = dir.join("save2.tar");
        legacy_save_tar(&save2, &[base.clone(), app2.clone()]);
        let cap2 = capture_image_sync(&save2, "sha256:img2", &images).unwrap();
        assert_eq!(cap2.layers[0], expected_base);
        assert_ne!(cap1.manifest_digest, cap2.manifest_digest);

        let blobs: Vec<_> = std::fs::read_dir(images.join(OCI_BLOBS_DIR)).unwrap().flatten().collect();
        assert_eq!(blobs.len(), 3 + 2 + 2);
        assert!(images.join(OCI_BLOBS_DIR).join(hex_sha256(&base)).exists());
        assert_eq!(read_index(&images).manifests.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn captures_oci_layout_save() {
        let dir = tmp();
        let images = dir.join("images");
        let layer = layer_tar("only");
        let save = dir.join("oci.tar");
        let cfg_hex = oci_save_tar(&save, std::slice::from_ref(&layer));
        let cap = capture_image_sync(&save, "sha256:oci-img", &images).unwrap();
        assert_eq!(cap.layers, vec![format!("sha256:{}", hex_sha256(&layer))]);
        assert!(images.join(OCI_BLOBS_DIR).join(&cfg_hex).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bundle_tar_holds_image_layout_files_and_blobs() {
        let dir = tmp();
        let images = dir.join("images");
        let base = layer_tar("base");
        let app = layer_tar("app");
        let save = dir.join("save.tar");
        let cfg = legacy_save_tar(&save, &[base.clone(), app.clone()]);
        let cap = capture_image_sync(&save, "sha256:img", &images).unwrap();

        let out = dir.join("image.tar");
        write_image_bundle_tar(&images, &cap.manifest_digest, &out).unwrap();

        let mut archive = tar::Archive::new(std::fs::File::open(&out).unwrap());
        let mut names = Vec::new();
        let mut docker_manifest = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            if name == OCI_MANIFEST_FILE {
                entry.read_to_end(&mut docker_manifest).unwrap();
            }
            names.push(name);
        }
        let manifest_hex = cap.manifest_digest.strip_prefix("sha256:").unwrap().to_string();
        assert_eq!(
            names,
            vec![
                OCI_LAYOUT_FILE.to_string(),
                OCI_INDEX_FILE.to_string(),
                OCI_MANIFEST_FILE.to_string(),
                format!("{OCI_BLOBS_DIR}/{manifest_hex}"),
                format!("{OCI_BLOBS_DIR}/{cfg}"),
                format!("{OCI_BLOBS_DIR}/{}", hex_sha256(&base)),
                format!("{OCI_BLOBS_DIR}/{}", hex_sha256(&app)),
            ]
        );
        let parsed: serde_json::Value = serde_json::from_slice(&docker_manifest).unwrap();
        assert_eq!(parsed[0]["Config"], format!("blobs/sha256/{cfg}"));
        assert_eq!(parsed[0]["Layers"].as_array().unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn layer_digest_mismatch_is_rejected() {
        let dir = tmp();
        let images = dir.join("images");
        let layer = layer_tar("x");
        let save = dir.join("bad.tar");
        let config = config_json(&[format!("sha256:{}", "0".repeat(64))]);
        let config_hex = hex_sha256(&config);
        let manifest = serde_json::json!([{ "Config": format!("{config_hex}.json"), "RepoTags": null, "Layers": ["layer0/layer.tar"] }]);
        let mut builder = tar::Builder::new(std::fs::File::create(&save).unwrap());
        write_member(&mut builder, "manifest.json", &serde_json::to_vec(&manifest).unwrap());
        write_member(&mut builder, &format!("{config_hex}.json"), &config);
        write_member(&mut builder, "layer0/layer.tar", &layer);
        builder.finish().unwrap();
        assert!(capture_image_sync(&save, "sha256:bad", &images).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prepare_upload_assets_yields_gzip_layers_and_json_blobs() {
        let dir = tmp();
        let layer_a = layer_tar("a");
        let layer_b = layer_tar("b");
        let save = dir.join("save.tar");
        legacy_save_tar(&save, &[layer_a.clone(), layer_b.clone()]);
        let out = dir.join("assets");
        let assets = prepare_upload_assets(&save, &out).unwrap();
        assert_eq!(assets.layers.len(), 2);
        assert_eq!(assets.layers[0], format!("sha256:{}", hex_sha256(&layer_a)));
        let config = std::fs::read(&assets.config_path).unwrap();
        assert_eq!(format!("sha256:{}", hex_sha256(&config)), assets.image_id);
        let manifest = std::fs::read(&assets.manifest_path).unwrap();
        assert_eq!(format!("sha256:{}", hex_sha256(&manifest)), assets.manifest_digest);
        let gz = std::fs::read(assets.layer_path(&assets.layers[1]).unwrap()).unwrap();
        let mut dec = flate2::read::GzDecoder::new(&gz[..]);
        let mut raw = Vec::new();
        dec.read_to_end(&mut raw).unwrap();
        assert_eq!(raw, layer_b, "layer asset gunzips to the original layer tar");
        assets.cleanup();
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_image_tar_only_carries_available_blobs() {
        let dir = tmp();
        let base = layer_tar("base");
        let app = layer_tar("app");
        let save = dir.join("save.tar");
        legacy_save_tar(&save, &[base.clone(), app.clone()]);
        let layout = dir.join("layout");
        let cap = capture_image_sync(&save, "sha256:img", &layout).unwrap();
        let blobs = layout.join(OCI_BLOBS_DIR);
        // Simulate a node that already has the base layer: drop it from the blob store.
        std::fs::remove_file(blobs.join(hex_sha256(&base))).unwrap();
        let out = dir.join("partial.tar");
        write_partial_image_tar(&layout, &cap.manifest_digest, &out).unwrap();
        let mut names = Vec::new();
        let mut archive = tar::Archive::new(std::fs::File::open(&out).unwrap());
        for entry in archive.entries().unwrap() {
            names.push(entry.unwrap().path().unwrap().to_string_lossy().into_owned());
        }
        assert!(names.iter().any(|n| n == &format!("{OCI_BLOBS_DIR}/{}", hex_sha256(&app))));
        assert!(
            !names.iter().any(|n| n.contains(&hex_sha256(&base))),
            "layers already in the node's store are omitted from the archive"
        );
        let mbytes = read_tar_member(&out, OCI_MANIFEST_FILE).unwrap().unwrap();
        let m: serde_json::Value = serde_json::from_slice(&mbytes).unwrap();
        assert_eq!(m[0]["Layers"].as_array().unwrap().len(), 2, "manifest still names every layer");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
