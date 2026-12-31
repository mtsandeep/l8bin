use super::archive::read_tar_member;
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
    let gz = std::fs::read(assets.ensure_layer_gz(&assets.layers[1]).unwrap().unwrap()).unwrap();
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

#[test]
fn gzipped_oci_hydrate_and_partial_tar_matches_diff_ids() {
    let dir = tmp();
    let base = layer_tar("base-v1");
    let app = layer_tar("app-v2");
    let base_diff_hex = hex_sha256(&base);
    let app_diff_hex = hex_sha256(&app);

    // Gzipped layers (as emitted by containerd / Docker Desktop OCI docker save),
    // where the tar member digest differs from the uncompressed diffID.
    let gzip_bytes = |raw: &[u8]| -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    };
    let base_gz = gzip_bytes(&base);
    let app_gz = gzip_bytes(&app);
    let save = dir.join("oci-gz.tar");
    let config = config_json(&[format!("sha256:{base_diff_hex}"), format!("sha256:{app_diff_hex}")]);
    let config_hex = hex_sha256(&config);
    let manifest = serde_json::json!([{
        "Config": format!("blobs/sha256/{config_hex}"),
        "RepoTags": null,
        "Layers": [
            format!("blobs/sha256/{}", hex_sha256(&base_gz)),
            format!("blobs/sha256/{}", hex_sha256(&app_gz)),
        ]
    }]);
    let mut builder = tar::Builder::new(std::fs::File::create(&save).unwrap());
    write_member(&mut builder, "manifest.json", &serde_json::to_vec(&manifest).unwrap());
    write_member(&mut builder, &format!("blobs/sha256/{config_hex}"), &config);
    write_member(&mut builder, &format!("blobs/sha256/{}", hex_sha256(&base_gz)), &base_gz);
    write_member(&mut builder, &format!("blobs/sha256/{}", hex_sha256(&app_gz)), &app_gz);
    builder.finish().unwrap();

    // 1. CLI prepares assets.
    let assets = prepare_upload_assets(&save, &dir.join("assets")).unwrap();
    assert_eq!(assets.layers.len(), 2);

    // 2. Server receives only config + manifest (both layers cached on node).
    let blobstore = dir.join("blobstore");
    std::fs::create_dir_all(&blobstore).unwrap();
    std::fs::copy(&assets.config_path, blobstore.join(&config_hex)).unwrap();
    let manifest_hex = assets.manifest_digest.strip_prefix("sha256:").unwrap();
    std::fs::copy(&assets.manifest_path, blobstore.join(manifest_hex)).unwrap();

    // 3. Server detects missing diffIDs in blobstore and hydrates them from local docker save.
    let missing = missing_layer_diff_ids(&blobstore, &assets.manifest_digest).unwrap();
    assert_eq!(missing.len(), 2);
    let wanted: std::collections::HashSet<String> = missing.into_iter().collect();
    extract_layers_from_save_tar(&save, &wanted, &blobstore).unwrap();
    assert!(missing_layer_diff_ids(&blobstore, &assets.manifest_digest).unwrap().is_empty());

    // 4. Server builds the loadable tar: manifest.json and OCI ImageManifest both point to diffIDs.
    let out = dir.join("load.tar");
    write_partial_image_tar(&blobstore, &assets.manifest_digest, &out).unwrap();
    let mbytes = read_tar_member(&out, OCI_MANIFEST_FILE).unwrap().unwrap();
    let m: serde_json::Value = serde_json::from_slice(&mbytes).unwrap();
    assert_eq!(
        m[0]["Layers"],
        serde_json::json!([format!("{OCI_BLOBS_DIR}/{base_diff_hex}"), format!("{OCI_BLOBS_DIR}/{app_diff_hex}")])
    );
    let idx_bytes = read_tar_member(&out, OCI_INDEX_FILE).unwrap().unwrap();
    let idx: ImageIndex = serde_json::from_slice(&idx_bytes).unwrap();
    let rewritten_hex = idx.manifests[0].digest.strip_prefix("sha256:").unwrap();
    let oci_m_bytes = read_tar_member(&out, &format!("{OCI_BLOBS_DIR}/{rewritten_hex}")).unwrap().unwrap();
    let oci_m: ImageManifest = serde_json::from_slice(&oci_m_bytes).unwrap();
    assert_eq!(oci_m.layers[0].digest, format!("sha256:{base_diff_hex}"));
    assert_eq!(oci_m.layers[0].media_type, MEDIA_TYPE_LAYER_TAR);
    assert_eq!(oci_m.layers[1].digest, format!("sha256:{app_diff_hex}"));
    assert!(read_tar_member(&out, &format!("{OCI_BLOBS_DIR}/{base_diff_hex}")).unwrap().is_some());
    assert!(read_tar_member(&out, &format!("{OCI_BLOBS_DIR}/{app_diff_hex}")).unwrap().is_some());

    assets.cleanup();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_capture_legacy_and_dedupes_shared_layers() {
    let dir = tmp();
    let images = dir.join("images");
    let base = layer_tar("stream-base");
    let app1 = layer_tar("stream-app-one");
    let app2 = layer_tar("stream-app-two");

    let save1 = dir.join("save1.tar");
    let cfg1 = legacy_save_tar(&save1, &[base.clone(), app1.clone()]);
    let cap1 = capture_image_stream_sync(std::fs::File::open(&save1).unwrap(), "sha256:img1", &images, None).unwrap();
    assert!(images.join(OCI_BLOBS_DIR).join(&cfg1).exists());
    assert_eq!(cap1.layers.len(), 2);

    let save2 = dir.join("save2.tar");
    legacy_save_tar(&save2, &[base.clone(), app2.clone()]);
    let cap2 = capture_image_stream_sync(std::fs::File::open(&save2).unwrap(), "sha256:img2", &images, None).unwrap();
    assert_eq!(cap2.layers[0], cap1.layers[0]);
    assert_ne!(cap1.manifest_digest, cap2.manifest_digest);

    // 3 unique layers + 2 configs + 2 manifests, no stray .tmp-* files.
    let blobs: Vec<_> = std::fs::read_dir(images.join(OCI_BLOBS_DIR)).unwrap().flatten().collect();
    assert_eq!(blobs.len(), 3 + 2 + 2);
    assert!(!blobs.iter().any(|e| e.file_name().to_string_lossy().starts_with(".tmp-")));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn stream_capture_oci_with_manifest_last_and_skips_existing_blob() {
    let dir = tmp();
    let images = dir.join("images");
    let layer = layer_tar("manifest-last");
    let layer_hex = hex_sha256(&layer);
    let diff_ids = vec![format!("sha256:{layer_hex}")];
    let config = config_json(&diff_ids);
    let config_hex = hex_sha256(&config);

    // Build an OCI save tar with layer + config FIRST and manifest.json LAST.
    let save = dir.join("late-manifest.tar");
    let mut builder = tar::Builder::new(std::fs::File::create(&save).unwrap());
    write_member(&mut builder, "oci-layout", OCI_LAYOUT_JSON.as_bytes());
    write_member(&mut builder, &format!("blobs/sha256/{layer_hex}"), &layer);
    write_member(&mut builder, &format!("blobs/sha256/{config_hex}"), &config);
    let docker_manifest = serde_json::json!([{
        "Config": format!("blobs/sha256/{config_hex}"),
        "RepoTags": null,
        "Layers": [format!("blobs/sha256/{layer_hex}")]
    }]);
    write_member(&mut builder, OCI_MANIFEST_FILE, &serde_json::to_vec(&docker_manifest).unwrap());
    builder.finish().unwrap();

    // Pre-populate the layer blob and record its mtime so we verify it is skipped.
    let blob_dir = images.join(OCI_BLOBS_DIR);
    std::fs::create_dir_all(&blob_dir).unwrap();
    let existing_layer = blob_dir.join(&layer_hex);
    std::fs::write(&existing_layer, &layer).unwrap();
    let before_mtime = std::fs::metadata(&existing_layer).unwrap().modified().unwrap();

    let cap = capture_image_stream_sync(std::fs::File::open(&save).unwrap(), "sha256:late", &images, None).unwrap();
    assert_eq!(cap.layers, diff_ids);
    let after_mtime = std::fs::metadata(&existing_layer).unwrap().modified().unwrap();
    assert_eq!(before_mtime, after_mtime, "existing OCI blob must be skipped without rewriting");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn stream_capture_error_cleans_up_created_blobs() {
    let dir = tmp();
    let images = dir.join("images");
    let layer = layer_tar("bad-diff");
    let wrong_diff = vec![format!("sha256:{}", "0".repeat(64))];
    let config = config_json(&wrong_diff);
    let config_hex = hex_sha256(&config);
    let save = dir.join("bad.tar");
    let mut builder = tar::Builder::new(std::fs::File::create(&save).unwrap());
    write_member(&mut builder, "layer0/layer.tar", &layer);
    write_member(&mut builder, &format!("{config_hex}.json"), &config);
    let docker_manifest = serde_json::json!([{
        "Config": format!("{config_hex}.json"),
        "RepoTags": null,
        "Layers": ["layer0/layer.tar"]
    }]);
    write_member(&mut builder, OCI_MANIFEST_FILE, &serde_json::to_vec(&docker_manifest).unwrap());
    builder.finish().unwrap();

    assert!(capture_image_stream_sync(std::fs::File::open(&save).unwrap(), "sha256:bad", &images, None).is_err());
    let blobs: Vec<_> = std::fs::read_dir(images.join(OCI_BLOBS_DIR)).unwrap().flatten().collect();
    assert!(blobs.is_empty(), "failed stream capture must clean up newly created blobs");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn full_tar_is_tagged_and_named_by_the_manifest_the_server_looks_for() {
    let dir = tmp();
    let save = dir.join("save.tar");
    legacy_save_tar(&save, &[layer_tar("base"), layer_tar("app")]);
    let assets = prepare_upload_assets(&save, &dir.join("assets")).unwrap();
    let (first, second) = (dir.join("1.tar.gz"), dir.join("2.tar.gz"));
    assets.write_full_tar_gz("l8b/app-web", &first).unwrap();
    assets.write_full_tar_gz("l8b/app-web", &second).unwrap();
    assert_eq!(hash_file(&first).unwrap(), hash_file(&second).unwrap(), "a rerun can resume");

    let tar = dir.join("full.tar");
    let mut plain = flate2::read::GzDecoder::new(std::fs::File::open(&first).unwrap());
    std::io::copy(&mut plain, &mut std::fs::File::create(&tar).unwrap()).unwrap();
    let index: ImageIndex = serde_json::from_slice(&read_tar_member(&tar, OCI_INDEX_FILE).unwrap().unwrap()).unwrap();
    assert_eq!(index.manifests[0].digest, assets.manifest_digest);
    assert_eq!(index.manifests[0].annotations["io.containerd.image.name"], "docker.io/l8b/app-web:latest");
    let docker: serde_json::Value =
        serde_json::from_slice(&read_tar_member(&tar, OCI_MANIFEST_FILE).unwrap().unwrap()).unwrap();
    assert_eq!(docker[0]["RepoTags"], serde_json::json!(["l8b/app-web:latest"]));
    let _ = std::fs::remove_dir_all(&dir);
}
