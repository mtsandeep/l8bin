use super::cache::{prune_image_cache, read_cached_image, reclaimable_cache_bytes, write_cached_image_meta};
use super::*;

#[test]
fn validates_dedupes_and_trims_image_refs() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let refs =
        validate_image_refs(&[format!(" {digest} "), digest.clone(), format!("sha256:{}", "b".repeat(64))]).unwrap();
    assert_eq!(refs, vec![digest, format!("sha256:{}", "b".repeat(64))]);
}

#[test]
fn rejects_non_sha256_image_refs() {
    assert!(validate_image_refs(&["docker.io/library/nginx:latest".to_string()]).is_err());
    assert!(validate_image_refs(&["sha256:abc".to_string()]).is_err());
    assert!(validate_image_refs(&[]).unwrap().is_empty());
}

#[test]
fn captured_image_json_shape() {
    let image = RusticCapturedImage {
        image_ref: format!("sha256:{}", "c".repeat(64)),
        manifest_digest: format!("sha256:{}", "d".repeat(64)),
        layers: vec![format!("sha256:{}", "e".repeat(64))],
    };
    let json = serde_json::to_value(&image).unwrap();
    assert_eq!(json["image_ref"], image.image_ref);
    assert_eq!(json["manifest_digest"], image.manifest_digest);
    assert_eq!(json["layers"][0], image.layers[0]);
}

#[test]
fn image_cache_meta_roundtrip_and_integrity_check() {
    use crate::image_layout::{Descriptor, MEDIA_TYPE_MANIFEST, hex_sha256};

    let root = std::env::temp_dir().join(format!("l8b-cache-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
    std::fs::create_dir_all(root.join("blobs").join("sha256")).unwrap();
    let blob = |hex: &str| root.join("blobs").join("sha256").join(hex);
    let desc = |hex: String| Descriptor {
        media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        digest: format!("sha256:{hex}"),
        size: 3,
        annotations: Default::default(),
    };
    let manifest = crate::image_layout::ImageManifest {
        schema_version: 2,
        media_type: MEDIA_TYPE_MANIFEST.to_string(),
        config: desc("c".repeat(64)),
        layers: vec![desc("l".repeat(64))],
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let manifest_hex = hex_sha256(&manifest_bytes);
    std::fs::write(blob(&manifest_hex), &manifest_bytes).unwrap();
    std::fs::write(blob(&"c".repeat(64)), b"cfg").unwrap();
    std::fs::write(blob(&"l".repeat(64)), b"layer").unwrap();
    let meta = RusticCapturedImage {
        image_ref: format!("sha256:{}", "a".repeat(64)),
        manifest_digest: format!("sha256:{manifest_hex}"),
        layers: vec![format!("sha256:{}", "d".repeat(64))],
    };
    write_cached_image_meta(&root, &meta).unwrap();
    assert!(read_cached_image(&root, &meta.image_ref).is_some());
    std::fs::remove_file(blob(&"l".repeat(64))).unwrap();
    assert!(read_cached_image(&root, &meta.image_ref).is_none());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn prune_image_cache_rewrites_index_json() {
    use crate::image_layout::{Descriptor, ImageIndex, MEDIA_TYPE_MANIFEST, read_index, write_index};

    let root = std::env::temp_dir().join(format!("l8b-prune-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
    std::fs::create_dir_all(root.join("blobs").join("sha256")).unwrap();
    let make_desc = |hex: &str| Descriptor {
        media_type: MEDIA_TYPE_MANIFEST.to_string(),
        digest: format!("sha256:{hex}"),
        size: 10,
        annotations: Default::default(),
    };
    let keep_manifest = "1".repeat(64);
    let drop_manifest = "2".repeat(64);
    let mut index = ImageIndex::new();
    index.manifests = vec![make_desc(&keep_manifest), make_desc(&drop_manifest)];
    write_index(&root, &index).unwrap();
    std::fs::write(root.join("blobs/sha256").join(&keep_manifest), b"{}").unwrap();
    std::fs::write(root.join("blobs/sha256").join(&drop_manifest), b"{}").unwrap();
    let kept = RusticCapturedImage {
        image_ref: format!("sha256:{}", "a".repeat(64)),
        manifest_digest: format!("sha256:{keep_manifest}"),
        layers: Vec::new(),
    };
    write_cached_image_meta(&root, &kept).unwrap();

    prune_image_cache(&root, &[kept]);

    let pruned = read_index(&root);
    assert_eq!(pruned.manifests.len(), 1);
    assert_eq!(pruned.manifests[0].digest, format!("sha256:{keep_manifest}"));
    assert!(!root.join("blobs/sha256").join(&drop_manifest).exists());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn reclaimable_cache_bytes_excludes_kept_hit_blobs() {
    use crate::image_layout::{Descriptor, MEDIA_TYPE_MANIFEST};

    let root = std::env::temp_dir().join(format!("l8b-reclaim-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
    let blobs = root.join("blobs/sha256");
    std::fs::create_dir_all(&blobs).unwrap();
    let kept_layer = "a".repeat(64);
    let old_layer = "b".repeat(64);
    let kept_cfg = "c".repeat(64);
    let desc = |hex: &str| Descriptor {
        media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        digest: format!("sha256:{hex}"),
        size: 10,
        annotations: Default::default(),
    };
    let manifest = crate::image_layout::ImageManifest {
        schema_version: 2,
        media_type: MEDIA_TYPE_MANIFEST.to_string(),
        config: desc(&kept_cfg),
        layers: vec![desc(&kept_layer)],
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let manifest_hex = crate::image_layout::hex_sha256(&manifest_bytes);
    std::fs::write(blobs.join(&manifest_hex), &manifest_bytes).unwrap();
    std::fs::write(blobs.join(&kept_cfg), b"cfg").unwrap();
    std::fs::write(blobs.join(&kept_layer), b"0123456789").unwrap();
    std::fs::write(blobs.join(&old_layer), b"old-layer-bytes!!").unwrap(); // 17 bytes
    std::fs::write(blobs.join(".tmp-stale"), b"12345").unwrap(); // 5 bytes

    let hit = RusticCapturedImage {
        image_ref: format!("sha256:{}", "1".repeat(64)),
        manifest_digest: format!("sha256:{manifest_hex}"),
        layers: vec![format!("sha256:{kept_layer}")],
    };
    assert_eq!(reclaimable_cache_bytes(&root, &[hit]), 22);
    std::fs::remove_dir_all(&root).ok();
}
