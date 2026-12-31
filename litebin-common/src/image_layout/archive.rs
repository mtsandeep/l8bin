use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{
    CapturedImage, Descriptor, DockerSaveEntry, ImageConfig, ImageIndex, ImageManifest, MEDIA_TYPE_CONFIG,
    MEDIA_TYPE_INDEX, MEDIA_TYPE_LAYER_TAR, MEDIA_TYPE_LAYER_TAR_GZIP, MEDIA_TYPE_MANIFEST, OCI_BLOBS_DIR,
    OCI_INDEX_FILE, OCI_LAYOUT_FILE, OCI_LAYOUT_JSON, OCI_MANIFEST_FILE, add_to_index, ensure_layout, hex_sha256,
    require_sha256, unique_suffix, write_verified_blob,
};

fn read_save_manifest_and_config(save_tar: &Path) -> anyhow::Result<(DockerSaveEntry, Vec<u8>, ImageConfig)> {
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
    Ok((entry, config_bytes, config))
}

fn normalize_member(name: &str) -> &str {
    name.strip_prefix("./").unwrap_or(name)
}

struct TarMember {
    offset: u64,
    size: u64,
}

fn index_tar_members(path: &Path) -> anyhow::Result<HashMap<String, TarMember>> {
    let mut archive = tar::Archive::new(std::fs::File::open(path)?);
    let mut index = HashMap::new();
    for entry in archive.entries()? {
        let entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw = entry.path()?.to_string_lossy().into_owned();
        index
            .entry(normalize_member(&raw).to_string())
            .or_insert(TarMember { offset: entry.raw_file_position(), size: entry.size() });
    }
    Ok(index)
}

fn read_indexed_member(path: &Path, member: &TarMember) -> anyhow::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(member.offset))?;
    let size = usize::try_from(member.size).map_err(|_| anyhow::anyhow!("tar member too large"))?;
    let mut bytes = vec![0u8; size];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Split a `docker save` archive (OCI-layout or legacy format) into the blob store.
/// Blobs already present are kept — shared layers are stored once.
pub fn capture_image_sync(save_tar: &Path, image_ref: &str, images_root: &Path) -> anyhow::Result<CapturedImage> {
    ensure_layout(images_root)?;
    let blobs = images_root.join(OCI_BLOBS_DIR);
    let index = index_tar_members(save_tar)?;
    let manifest_member = index
        .get(OCI_MANIFEST_FILE)
        .ok_or_else(|| anyhow::anyhow!("docker save archive has no {OCI_MANIFEST_FILE}"))?;
    let manifest_bytes = read_indexed_member(save_tar, manifest_member)?;
    let entries: Vec<DockerSaveEntry> = serde_json::from_slice(&manifest_bytes)?;
    let entry = entries.into_iter().next().ok_or_else(|| anyhow::anyhow!("empty {OCI_MANIFEST_FILE}"))?;
    let config_name = normalize_member(&entry.config);
    let config_member = index
        .get(config_name)
        .ok_or_else(|| anyhow::anyhow!("docker save archive is missing config member '{}'", entry.config))?;
    let config_bytes = read_indexed_member(save_tar, config_member)?;
    let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
    if config.rootfs.diff_ids.len() != entry.layers.len() {
        anyhow::bail!(
            "config lists {} diffIDs but the archive has {} layers",
            config.rootfs.diff_ids.len(),
            entry.layers.len()
        );
    }
    let config_hex = hex_sha256(&config_bytes);
    write_blob(&blobs, &config_hex, &config_bytes)?;

    let mut layers = Vec::with_capacity(entry.layers.len());
    let mut save_file = std::fs::File::open(save_tar)?;
    for (i, member) in entry.layers.iter().enumerate() {
        let member_name = normalize_member(member);
        let indexed = index
            .get(member_name)
            .ok_or_else(|| anyhow::anyhow!("docker save archive is missing member '{member}'"))?;
        save_file.seek(SeekFrom::Start(indexed.offset))?;
        let reader = (&mut save_file).take(indexed.size);
        let (blob_hex, size, gzip) = copy_reader_to_blob(reader, &blobs)?;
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

const STREAM_METADATA_MAX_BYTES: u64 = 4 * 1024 * 1024;

struct StreamedBlob {
    hex: String,
    size: u64,
    gzip: bool,
    /// True when this call created the final blob file (safe to delete if unreferenced or on error).
    created_new: bool,
}

fn is_sha256_blob_member(member_name: &str) -> Option<&str> {
    let hex = member_name.strip_prefix("blobs/sha256/")?;
    if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) { Some(hex) } else { None }
}

fn peek_gzip_file(path: &Path) -> anyhow::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let mut head = [0u8; 2];
    let n = file.read(&mut head)?;
    Ok(n >= 2 && head[0] == 0x1f && head[1] == 0x8b)
}

fn is_gzip_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

/// Stream a `docker save` archive directly into the OCI blob store in a single
/// forward pass without staging a full tar file on disk.
///
/// Works for both legacy (`<id>/layer.tar`) and OCI-layout (`blobs/sha256/<hex>`)
/// archives, regardless of whether `manifest.json` appears before or after layers.
/// Existing `blobs/sha256/<hex>` entries are skipped without rewriting disk.
pub fn capture_image_stream_sync(
    reader: impl Read,
    image_ref: &str,
    images_root: &Path,
    min_free_bytes: Option<u64>,
) -> anyhow::Result<CapturedImage> {
    ensure_layout(images_root)?;
    let blobs = images_root.join(OCI_BLOBS_DIR);
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut members: HashMap<String, StreamedBlob> = HashMap::new();
    let mut created_hexes: Vec<String> = Vec::new();
    let mut result_ok = false;

    let outcome = (|| -> anyhow::Result<CapturedImage> {
        let mut archive = tar::Archive::new(reader);
        for entry_res in archive.entries()? {
            let mut tar_entry = entry_res?;
            if !tar_entry.header().entry_type().is_file() {
                continue;
            }
            let raw = tar_entry.path()?.to_string_lossy().into_owned();
            let member_name = normalize_member(&raw).to_string();

            if member_name == OCI_MANIFEST_FILE {
                if tar_entry.size() > STREAM_METADATA_MAX_BYTES {
                    anyhow::bail!("{OCI_MANIFEST_FILE} exceeds size limit");
                }
                let mut buf = Vec::with_capacity(usize::try_from(tar_entry.size())?);
                tar_entry.read_to_end(&mut buf)?;
                manifest_bytes = Some(buf);
                continue;
            }

            if matches!(member_name.as_str(), OCI_LAYOUT_FILE | OCI_INDEX_FILE | "repositories" | "VERSION")
                || member_name.ends_with("/VERSION")
                || member_name.ends_with("/json")
            {
                continue;
            }

            if let Some(hex) = is_sha256_blob_member(&member_name) {
                let hex = hex.to_string();
                let existing = blobs.join(&hex);
                if existing.is_file() {
                    let size = std::fs::metadata(&existing)?.len();
                    let gzip = peek_gzip_file(&existing)?;
                    members.entry(member_name).or_insert(StreamedBlob { hex, size, gzip, created_new: false });
                    continue;
                }
            }

            let streamed = copy_reader_to_blob_tracked(&mut tar_entry, &blobs, min_free_bytes)?;
            if streamed.created_new {
                created_hexes.push(streamed.hex.clone());
            }
            members.entry(member_name).or_insert(streamed);
        }

        let manifest_raw =
            manifest_bytes.ok_or_else(|| anyhow::anyhow!("docker save archive has no {OCI_MANIFEST_FILE}"))?;
        let entries: Vec<DockerSaveEntry> = serde_json::from_slice(&manifest_raw)?;
        let entry = entries.into_iter().next().ok_or_else(|| anyhow::anyhow!("empty {OCI_MANIFEST_FILE}"))?;

        let config_name = normalize_member(&entry.config);
        let config_blob = members
            .get(config_name)
            .ok_or_else(|| anyhow::anyhow!("docker save archive is missing config member '{}'", entry.config))?;
        let config_bytes = std::fs::read(blobs.join(&config_blob.hex))?;
        let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
        if config.rootfs.diff_ids.len() != entry.layers.len() {
            anyhow::bail!(
                "config lists {} diffIDs but the archive has {} layers",
                config.rootfs.diff_ids.len(),
                entry.layers.len()
            );
        }
        let config_hex = config_blob.hex.clone();

        let mut keep_hexes: HashSet<String> = HashSet::new();
        keep_hexes.insert(config_hex.clone());

        let mut layers = Vec::with_capacity(entry.layers.len());
        for (i, member) in entry.layers.iter().enumerate() {
            let member_name = normalize_member(member);
            let streamed = members
                .get(member_name)
                .ok_or_else(|| anyhow::anyhow!("docker save archive is missing member '{member}'"))?;
            let diff_id = &config.rootfs.diff_ids[i];
            let diff_hex = diff_id.strip_prefix("sha256:").unwrap_or(diff_id);
            if !streamed.gzip && streamed.hex != diff_hex {
                anyhow::bail!("layer '{member}' digest {} does not match diffID {diff_hex}", streamed.hex);
            }
            let media_type = if streamed.gzip { MEDIA_TYPE_LAYER_TAR_GZIP } else { MEDIA_TYPE_LAYER_TAR };
            keep_hexes.insert(streamed.hex.clone());
            layers.push(Descriptor {
                media_type: media_type.to_string(),
                digest: format!("sha256:{}", streamed.hex),
                size: streamed.size,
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
        keep_hexes.insert(manifest_hex.clone());

        let captured = CapturedImage {
            image_ref: image_ref.to_string(),
            config_digest: format!("sha256:{config_hex}"),
            manifest_digest: format!("sha256:{manifest_hex}"),
            manifest_size: manifest_bytes.len() as u64,
            layers: config.rootfs.diff_ids,
        };
        add_to_index(images_root, &captured)?;

        // Drop any newly created blobs that weren't referenced by config or layers.
        for hex in &created_hexes {
            if !keep_hexes.contains(hex) {
                let _ = std::fs::remove_file(blobs.join(hex));
            }
        }
        result_ok = true;
        Ok(captured)
    })();

    if !result_ok {
        for hex in &created_hexes {
            let _ = std::fs::remove_file(blobs.join(hex));
        }
    }
    outcome
}

/// Pack one stored image as a `docker load`-able bundle entry tar (OCI layout files +
/// docker-compat `manifest.json`), holding only that image's blobs.
pub fn write_image_bundle_tar(images_root: &Path, manifest_digest: &str, out_path: &Path) -> anyhow::Result<()> {
    write_oci_tar(&images_root.join(OCI_BLOBS_DIR), manifest_digest, None, std::fs::File::create(out_path)?, false)?;
    Ok(())
}

/// Write one stored image as a gzipped `docker load`-able tar tagged `image_ref`.
///
/// Unlike `docker save`, which names a Dockerfile build by an index that changes on every
/// build, the containerd image store then knows the image by its manifest digest.
pub fn write_tagged_image_tar_gz(
    images_root: &Path,
    manifest_digest: &str,
    image_ref: &str,
    out_path: &Path,
) -> anyhow::Result<()> {
    let out = std::io::BufWriter::new(std::fs::File::create(out_path)?);
    let gz = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    let gz = write_oci_tar(&images_root.join(OCI_BLOBS_DIR), manifest_digest, Some(image_ref), gz, false)?;
    gz.finish()?.flush()?;
    Ok(())
}

/// Build a `docker load`-able tar from `blobs_dir` (either an OCI layout root or a flat
/// blobstore) holding the config, OCI manifest, and available layer blobs. Layers that are
/// not there are still named, for a Docker store that already has them.
pub fn write_partial_image_tar(blobs_dir: &Path, manifest_digest: &str, out_path: &Path) -> anyhow::Result<()> {
    let oci_blobs = blobs_dir.join(OCI_BLOBS_DIR);
    let blobs = if oci_blobs.is_dir() { oci_blobs } else { blobs_dir.to_path_buf() };
    write_oci_tar(&blobs, manifest_digest, None, std::fs::File::create(out_path)?, true)?;
    Ok(())
}

fn write_oci_tar<W: Write>(
    blobs: &Path,
    manifest_digest: &str,
    image_ref: Option<&str>,
    out: W,
    allow_missing: bool,
) -> anyhow::Result<W> {
    let manifest_hex = require_sha256(manifest_digest, "manifest")?;
    let manifest_bytes = std::fs::read(blobs.join(manifest_hex))?;
    let mut manifest: ImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_hex = require_sha256(&manifest.config.digest, "config")?.to_owned();
    let config: ImageConfig = serde_json::from_slice(&std::fs::read(blobs.join(&config_hex))?)?;

    let mut layer_hexes: Vec<(String, bool)> = Vec::with_capacity(manifest.layers.len());
    let mut manifest_rewritten = false;
    for (i, layer) in manifest.layers.iter_mut().enumerate() {
        let blob_hex = require_sha256(&layer.digest, "layer")?.to_owned();
        if !allow_missing {
            layer_hexes.push((blob_hex, true));
            continue;
        }
        let diff_hex = config.rootfs.diff_ids.get(i).and_then(|d| d.strip_prefix("sha256:")).map(str::to_owned);
        if blobs.join(&blob_hex).exists() {
            layer_hexes.push((blob_hex, true));
        } else if let Some(hex) = diff_hex.as_deref().filter(|h| blobs.join(h).exists()) {
            if let Ok(meta) = std::fs::metadata(blobs.join(hex)) {
                layer.media_type = MEDIA_TYPE_LAYER_TAR.to_string();
                layer.digest = format!("sha256:{hex}");
                layer.size = meta.len();
                manifest_rewritten = true;
            }
            layer_hexes.push((hex.to_string(), true));
        } else {
            layer_hexes.push((diff_hex.unwrap_or(blob_hex), false));
        }
    }

    let (effective_digest, effective_hex, effective_bytes) = if manifest_rewritten {
        let bytes = serde_json::to_vec(&manifest)?;
        let hex = hex_sha256(&bytes);
        (format!("sha256:{hex}"), hex, bytes)
    } else {
        (manifest_digest.to_string(), manifest_hex.to_string(), manifest_bytes)
    };
    let image_ref = image_ref.map(|r| {
        let (repo, tag) = crate::docker::split_repo_tag(r);
        format!("{repo}:{tag}")
    });
    // containerd reads the tag from the index, the older store from `manifest.json`.
    let mut annotations = BTreeMap::new();
    if let Some(image_ref) = &image_ref {
        annotations.insert("io.containerd.image.name".to_string(), format!("docker.io/{image_ref}"));
    }
    let index = ImageIndex {
        schema_version: 2,
        media_type: MEDIA_TYPE_INDEX.to_string(),
        manifests: vec![Descriptor {
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            digest: effective_digest,
            size: effective_bytes.len() as u64,
            annotations,
        }],
    };
    let compat_layers: Vec<String> = layer_hexes.iter().map(|(h, _)| format!("{OCI_BLOBS_DIR}/{h}")).collect();
    let docker_manifest = serde_json::json!([{
        "Config": format!("{OCI_BLOBS_DIR}/{config_hex}"),
        "RepoTags": image_ref.map(|r| vec![r]),
        "Layers": compat_layers,
    }]);

    let mut builder = tar::Builder::new(out);
    builder.sparse(false);
    append_bytes(&mut builder, OCI_LAYOUT_FILE, OCI_LAYOUT_JSON.as_bytes())?;
    append_bytes(&mut builder, OCI_INDEX_FILE, &serde_json::to_vec(&index)?)?;
    append_bytes(&mut builder, OCI_MANIFEST_FILE, &serde_json::to_vec(&docker_manifest)?)?;
    append_bytes(&mut builder, &format!("{OCI_BLOBS_DIR}/{effective_hex}"), &effective_bytes)?;
    append_blob(&mut builder, blobs, &config_hex)?;
    for (hex, present) in &layer_hexes {
        if *present {
            append_blob(&mut builder, blobs, hex)?;
        }
    }
    Ok(builder.into_inner()?)
}

/// Return the image's layer `diffID`s that `blobstore` holds neither uncompressed nor as the
/// blob its manifest names.
pub fn missing_layer_diff_ids(blobstore: &Path, manifest_digest: &str) -> anyhow::Result<Vec<String>> {
    let manifest_hex = require_sha256(manifest_digest, "manifest")?;
    let manifest: ImageManifest = serde_json::from_slice(&std::fs::read(blobstore.join(manifest_hex))?)?;
    let config_hex = require_sha256(&manifest.config.digest, "config")?;
    let config: ImageConfig = serde_json::from_slice(&std::fs::read(blobstore.join(config_hex))?)?;
    let stored = |digest: &str| digest.strip_prefix("sha256:").is_some_and(|hex| blobstore.join(hex).exists());
    Ok(config
        .rootfs
        .diff_ids
        .into_iter()
        .enumerate()
        .filter(|(i, id)| !stored(id) && !manifest.layers.get(*i).is_some_and(|layer| stored(&layer.digest)))
        .map(|(_, id)| id)
        .collect())
}

/// Extract the requested layer `diffID`s from a `docker save` tar into `blobstore/<diff_hex>`,
/// decompressing gzipped layers so each stored blob matches its `diffID`.
pub fn extract_layers_from_save_tar(
    save_tar: &Path,
    needed_diff_ids: &HashSet<String>,
    blobstore: &Path,
) -> anyhow::Result<()> {
    if needed_diff_ids.is_empty() {
        return Ok(());
    }
    let (entry, _, config) = read_save_manifest_and_config(save_tar)?;
    let mut member_to_diff: HashMap<String, String> = HashMap::new();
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

    let mut archive = tar::Archive::new(std::fs::File::open(save_tar)?);
    for entry_res in archive.entries()? {
        let mut tar_entry = entry_res?;
        let path = tar_entry.path()?.into_owned();
        let raw = path.to_string_lossy();
        let norm = raw.strip_prefix("./").unwrap_or(&raw);
        let Some(diff_hex) = member_to_diff.get(norm) else {
            continue;
        };
        let mut head = [0u8; 2];
        let head_n = tar_entry.read(&mut head)?;
        let is_gzip = head_n >= 2 && head[0] == 0x1f && head[1] == 0x8b;
        let chained = std::io::Read::chain(std::io::Cursor::new(&head[..head_n]), tar_entry);
        write_verified_blob(blobstore, diff_hex, chained, is_gzip)?;
    }
    Ok(())
}

fn append_bytes<W: Write>(builder: &mut tar::Builder<W>, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

/// Fixed header fields, so the same image always gives the same tar and an upload can resume.
fn append_blob<W: Write>(builder: &mut tar::Builder<W>, blobs: &Path, hex: &str) -> anyhow::Result<()> {
    let file = std::fs::File::open(blobs.join(hex))?;
    let mut header = tar::Header::new_gnu();
    header.set_size(file.metadata()?.len());
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, format!("{OCI_BLOBS_DIR}/{hex}"), file)?;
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

pub(super) fn read_tar_member(tar_path: &Path, wanted: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let want = wanted.strip_prefix("./").unwrap_or(wanted);
    let mut archive = tar::Archive::new(std::fs::File::open(tar_path)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let raw = path.to_string_lossy();
        if raw.strip_prefix("./").unwrap_or(&raw) == want {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(Some(buf));
        }
    }
    Ok(None)
}

fn copy_reader_to_blob(reader: impl Read, blobs: &Path) -> anyhow::Result<(String, u64, bool)> {
    let streamed = copy_reader_to_blob_tracked(reader, blobs, None)?;
    Ok((streamed.hex, streamed.size, streamed.gzip))
}

fn free_bytes_for_path(path: &Path) -> Option<u64> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .iter()
        .filter(|disk| target.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(|disk| disk.available_space())
}

fn copy_reader_to_blob_tracked(
    mut reader: impl Read,
    blobs: &Path,
    min_free_bytes: Option<u64>,
) -> anyhow::Result<StreamedBlob> {
    let tmp = blobs.join(format!(".tmp-{}", unique_suffix()));
    let mut out = std::fs::File::create(&tmp)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut gzip = false;
    let mut first = true;
    let mut since_check = 0u64;
    let mut buf = vec![0u8; 128 * 1024];
    const FREE_CHECK_INTERVAL: u64 = 16 * 1024 * 1024;
    let write_res = (|| -> anyhow::Result<()> {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if first {
                gzip = is_gzip_bytes(&buf[..n]);
                first = false;
            }
            if let Some(floor) = min_free_bytes
                && since_check >= FREE_CHECK_INTERVAL
            {
                since_check = 0;
                if let Some(avail) = free_bytes_for_path(blobs)
                    && avail < floor
                {
                    anyhow::bail!(
                        "insufficient free space while streaming image blob: available {avail} bytes < floor {floor} bytes"
                    );
                }
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            size += n as u64;
            since_check += n as u64;
        }
        Ok(())
    })();
    drop(out);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let hex = hex::encode(hasher.finalize());
    let fin = blobs.join(&hex);
    let created_new = if fin.exists() {
        let _ = std::fs::remove_file(&tmp);
        false
    } else {
        std::fs::rename(&tmp, &fin)?;
        true
    };
    Ok(StreamedBlob { hex, size, gzip, created_new })
}
