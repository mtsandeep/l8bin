//! OCI image layout helpers shared by the orchestrator, the agent and the CLI:
//! split `docker save` archives into content-addressed blobs, assemble loadable
//! tars back out of a blob store, and prepare per-layer upload assets.

mod archive;
mod assets;
#[cfg(test)]
mod tests;

pub use archive::{
    capture_image_stream_sync, capture_image_sync, extract_layers_from_save_tar, missing_layer_diff_ids,
    write_image_bundle_tar, write_partial_image_tar, write_tagged_image_tar_gz,
};
pub use assets::{
    LayerAsset, UploadAssets, gzip_file, hash_chunks, hash_file, prepare_upload_assets, unpack_upload_bundle,
    verify_store_artifact_sync, write_upload_bundle,
};

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const OCI_LAYOUT_FILE: &str = "oci-layout";
pub const OCI_INDEX_FILE: &str = "index.json";
pub const OCI_MANIFEST_FILE: &str = "manifest.json";
pub const OCI_BLOBS_DIR: &str = "blobs/sha256";

pub(super) const OCI_LAYOUT_JSON: &str = r#"{"imageLayoutVersion":"1.0.0"}"#;
pub(super) const MEDIA_TYPE_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub(super) const MEDIA_TYPE_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub(super) const MEDIA_TYPE_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub(super) const MEDIA_TYPE_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
pub(super) const MEDIA_TYPE_LAYER_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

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
pub(super) struct DockerSaveEntry {
    #[serde(rename = "Config")]
    pub(super) config: String,
    #[serde(rename = "Layers", default)]
    pub(super) layers: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ImageConfig {
    pub(super) rootfs: ImageRootFs,
}

#[derive(Debug, Deserialize)]
pub(super) struct ImageRootFs {
    #[serde(rename = "diff_ids", default)]
    pub(super) diff_ids: Vec<String>,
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

pub(super) fn unique_suffix() -> String {
    format!("{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>())
}

pub(super) fn hex_sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(super) fn require_sha256<'a>(digest: &'a str, label: &str) -> anyhow::Result<&'a str> {
    digest.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("{label} digest '{digest}' is not sha256"))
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

pub(super) fn add_to_index(images_root: &Path, captured: &CapturedImage) -> anyhow::Result<()> {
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

/// Stream `reader` (gunzipping when `gzip` is true) to `out` and return its hex SHA-256.
pub(super) fn stream_hash_to_file(mut reader: impl Read, out: &mut impl Write, gzip: bool) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut copy_loop = |src: &mut dyn Read| -> anyhow::Result<()> {
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        Ok(())
    };
    if gzip {
        let mut dec = flate2::read::GzDecoder::new(reader);
        copy_loop(&mut dec)?;
    } else {
        copy_loop(&mut reader)?;
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Atomically write `reader` (optionally gunzipped) to `blobstore/<expected_hex>`,
/// verifying its SHA-256 digest before renaming into place.
pub(super) fn write_verified_blob(
    blobstore: &Path,
    expected_hex: &str,
    reader: impl Read,
    gzip: bool,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(blobstore)?;
    let fin = blobstore.join(expected_hex);
    if fin.exists() {
        return Ok(());
    }
    let tmp = blobstore.join(format!(".tmp-{}", unique_suffix()));
    let res = (|| -> anyhow::Result<String> {
        let mut out = std::fs::File::create(&tmp)?;
        stream_hash_to_file(reader, &mut out, gzip)
    })();
    match res {
        Ok(got) if got == expected_hex => {
            std::fs::rename(&tmp, &fin)?;
            Ok(())
        }
        Ok(got) => {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("blob digest mismatch: expected {expected_hex}, got {got}")
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}
