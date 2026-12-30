use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{
    ImageManifest, MEDIA_TYPE_LAYER_TAR, MEDIA_TYPE_LAYER_TAR_GZIP, OCI_BLOBS_DIR, capture_image_sync, require_sha256,
    write_verified_blob,
};

/// A single layer blob extracted from a save tar, compressed lazily on demand.
#[derive(Debug, Clone)]
pub struct LayerAsset {
    pub diff_id: String,
    /// Source blob path in the extracted layout.
    pub source_path: PathBuf,
    /// True if `source_path` is already gzip-compressed.
    pub already_gzipped: bool,
    /// Destination path when materialized as a `.tar.gz` upload artifact.
    pub gz_path: PathBuf,
}

/// Verified upload assets carved out of a built image.
/// Layers are only gzip-compressed when requested via [`UploadAssets::ensure_layer_gz`].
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
    /// Per-layer blob metadata (compressed lazily).
    pub layer_assets: Vec<LayerAsset>,
    /// Temp dir holding all the above; remove when done.
    pub dir: PathBuf,
}

impl UploadAssets {
    /// Return the path to the gzip-compressed layer tar for `diff_id`,
    /// compressing it on first request if it was stored uncompressed.
    pub fn ensure_layer_gz(&self, diff_id: &str) -> anyhow::Result<Option<PathBuf>> {
        let Some(layer) = self.layer_assets.iter().find(|l| l.diff_id == diff_id) else {
            return Ok(None);
        };
        if layer.already_gzipped {
            return Ok(Some(layer.source_path.clone()));
        }
        if !layer.gz_path.exists() {
            if let Some(parent) = layer.gz_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            gzip_file(&layer.source_path, &layer.gz_path)?;
        }
        Ok(Some(layer.gz_path.clone()))
    }

    /// Remove the temp dir holding the assets.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Carve a `docker save` archive into per-artifact upload files:
/// config + OCI manifest blobs as raw JSON, and layer metadata pointing at the
/// extracted blobs (gzip-normalized lazily via [`UploadAssets::ensure_layer_gz`]).
/// Fails (→ caller falls back to the full-tar upload) for unsupported layer encodings.
pub fn prepare_upload_assets(save_tar: &Path, out_dir: &Path) -> anyhow::Result<UploadAssets> {
    let layout = out_dir.join("layout");
    let layers_dir = out_dir.join("layers");
    std::fs::create_dir_all(&layers_dir)?;
    let captured = capture_image_sync(save_tar, "upload", &layout)?;
    let blobs = layout.join(OCI_BLOBS_DIR);

    let manifest_hex = require_sha256(&captured.manifest_digest, "manifest")?;
    let config_hex = require_sha256(&captured.config_digest, "config")?;
    let manifest: ImageManifest = serde_json::from_slice(&std::fs::read(blobs.join(manifest_hex))?)?;
    if manifest.layers.len() != captured.layers.len() {
        anyhow::bail!("manifest layer count does not match config diffIDs");
    }

    let config_path = out_dir.join("config.json");
    let manifest_path = out_dir.join("manifest.json");
    std::fs::copy(blobs.join(config_hex), &config_path)?;
    std::fs::copy(blobs.join(manifest_hex), &manifest_path)?;

    let mut layer_assets = Vec::with_capacity(captured.layers.len());
    for (i, diff_id) in captured.layers.iter().enumerate() {
        let desc = &manifest.layers[i];
        let blob_hex = require_sha256(&desc.digest, "layer")?;
        let source_path = blobs.join(blob_hex);
        let hex = diff_id.strip_prefix("sha256:").unwrap_or(diff_id);
        let gz_path = layers_dir.join(format!("{hex}.tar.gz"));
        let already_gzipped = if desc.media_type == MEDIA_TYPE_LAYER_TAR && blob_hex == hex {
            false
        } else if desc.media_type == MEDIA_TYPE_LAYER_TAR_GZIP {
            true
        } else {
            anyhow::bail!("unsupported layer media type '{}'", desc.media_type);
        };
        layer_assets.push(LayerAsset { diff_id: diff_id.clone(), source_path, already_gzipped, gz_path });
    }

    Ok(UploadAssets {
        image_id: captured.config_digest,
        manifest_digest: captured.manifest_digest,
        layers: captured.layers,
        config_path,
        manifest_path,
        layer_assets,
        dir: out_dir.to_path_buf(),
    })
}

/// Gzip-compress `src` into `dest` using buffered I/O.
pub fn gzip_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let input = std::fs::File::open(src)?;
    let out = std::fs::File::create(dest)?;
    let mut reader = BufReader::new(input);
    let mut encoder = flate2::write::GzEncoder::new(BufWriter::new(out), flate2::Compression::default());
    std::io::copy(&mut reader, &mut encoder)?;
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
    let expected = require_sha256(digest, "artifact")?;
    let reader = ChunkReader { dir: chunks_dir.to_path_buf(), index: 0, total, current: None };
    write_verified_blob(blobstore, expected, reader, compressed)
}

/// Pack upload artifacts (`(digest, file)`) into one tar, each entry named by its digest
/// hex. The same artifacts always give the same bytes, so an interrupted upload resumes.
pub fn write_upload_bundle(artifacts: &[(String, PathBuf)], dest: &Path) -> anyhow::Result<()> {
    let mut builder = tar::Builder::new(BufWriter::new(std::fs::File::create(dest)?));
    for (digest, path) in artifacts {
        let file = std::fs::File::open(path)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(file.metadata()?.len());
        header.set_mode(0o644);
        header.set_mtime(0);
        builder.append_data(&mut header, require_sha256(digest, "artifact")?, BufReader::new(file))?;
    }
    builder.into_inner()?.into_inner().map_err(|e| e.into_error())?;
    Ok(())
}

/// Unpack a staged bundle into the blob store, verifying every entry against its digest.
/// Fails unless the bundle holds all of `artifacts` and nothing else.
pub fn unpack_upload_bundle(
    chunks_dir: &Path,
    total: u64,
    artifacts: &[String],
    is_compressed: impl Fn(&str) -> bool,
    blobstore: &Path,
) -> anyhow::Result<()> {
    let mut pending: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for digest in artifacts {
        pending.insert(require_sha256(digest, "artifact")?, digest);
    }
    let reader = ChunkReader { dir: chunks_dir.to_path_buf(), index: 0, total, current: None };
    let mut archive = tar::Archive::new(BufReader::new(reader));
    for entry in archive.entries()? {
        let entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        let digest = pending
            .remove(name.as_str())
            .filter(|_| entry.header().entry_type().is_file())
            .ok_or_else(|| anyhow::anyhow!("unexpected entry '{name}' in the bundle"))?;
        write_verified_blob(blobstore, &name, entry, is_compressed(digest))?;
    }
    if !pending.is_empty() {
        anyhow::bail!("bundle is missing {:?}", pending.values().collect::<Vec<_>>());
    }
    Ok(())
}

/// Hex SHA-256 of a file.
pub fn hash_file(path: &Path) -> anyhow::Result<String> {
    hash_reader(std::fs::File::open(path)?)
}

/// Hex SHA-256 of staged chunks `0..total` in order.
pub fn hash_chunks(chunks_dir: &Path, total: u64) -> anyhow::Result<String> {
    hash_reader(ChunkReader { dir: chunks_dir.to_path_buf(), index: 0, total, current: None })
}

fn hash_reader(mut reader: impl Read) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}
