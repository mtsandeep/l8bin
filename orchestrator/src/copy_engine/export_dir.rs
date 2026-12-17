//! Export directory layout: staging, commit markers, and packing a bundle from a directory.

use std::path::{Path, PathBuf};

use super::{bundle, manifest::ExportManifest, oci, tree};

pub const LAST_OK: &str = "LAST_OK";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const MANIFEST_SHA_FILE: &str = "MANIFEST.sha256";
pub const PROJECT_DIR: &str = "project";
pub const VOLUMES_DIR: &str = "volumes";
pub const IMAGES_DIR: &str = "images";

/// Hidden staging directory inside the exports folder.
pub fn stage_dir(exports_dir: &Path, project_id: &str) -> PathBuf {
    exports_dir.join(format!(".{}.part-{}", project_id, uuid::Uuid::new_v4().simple()))
}

/// Write `manifest.json` and `MANIFEST.sha256` into the export directory.
pub fn write_manifest_files(dir: &Path, manifest_json: &[u8]) -> anyhow::Result<()> {
    std::fs::write(dir.join(MANIFEST_FILE), manifest_json)?;
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(manifest_json));
    std::fs::write(dir.join(MANIFEST_SHA_FILE), format!("{digest}  {MANIFEST_FILE}\n"))?;
    Ok(())
}

/// Commit marker — written last; its presence means the directory is complete.
pub fn write_last_ok(dir: &Path) -> anyhow::Result<()> {
    std::fs::write(dir.join(LAST_OK), format!("{}\n", chrono::Utc::now().timestamp()))?;
    Ok(())
}

/// Replace `final_dir` with the fully-built staging directory.
pub async fn commit_dir(stage: &Path, final_dir: &Path) -> anyhow::Result<()> {
    let base = final_dir.file_name().and_then(|n| n.to_str()).unwrap_or("export");
    let old = final_dir.with_file_name(format!(".{base}.old-{}", uuid::Uuid::new_v4().simple()));
    let had_old = tokio::fs::try_exists(final_dir).await.unwrap_or(false);
    if had_old {
        tokio::fs::rename(final_dir, &old).await?;
    }
    if let Err(e) = tokio::fs::rename(stage, final_dir).await {
        if had_old {
            let _ = tokio::fs::rename(&old, final_dir).await;
        }
        return Err(e.into());
    }
    if had_old {
        let _ = tokio::fs::remove_dir_all(&old).await;
    }
    Ok(())
}

enum PlanItem {
    Project { entry: String },
    Volume { entry: String, dir_rel: String },
    Image { entry: String, manifest_digest: String },
}

/// Pack the gzip bundle from an export directory (`manifest.json`, `project.tar`,
/// `volumes/<scoped>.tar`, `images/<slug>.tar` — the import format).
pub async fn pack_bundle_from_dir(
    dir: &Path,
    manifest: &ExportManifest,
    manifest_json: &[u8],
    out_path: &Path,
    tmp_dir: &Path,
) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(tmp_dir).await?;

    let mut plan: Vec<PlanItem> = vec![PlanItem::Project { entry: bundle::PROJECT_ENTRY.to_string() }];
    for payload in manifest.payloads.iter().filter(|p| p.kind == "volume") {
        let scoped =
            payload.name.strip_prefix("volumes/").and_then(|n| n.strip_suffix(".tar")).unwrap_or(&payload.name);
        let dir_rel = payload.dir.clone().unwrap_or_else(|| format!("{VOLUMES_DIR}/{}", tree::slug(scoped)));
        plan.push(PlanItem::Volume { entry: payload.name.clone(), dir_rel });
    }
    for image in &manifest.images {
        if let (Some(file), Some(digest)) = (image.file.clone(), image.manifest_digest.clone()) {
            plan.push(PlanItem::Image { entry: file, manifest_digest: digest });
        }
    }
    plan.reverse();

    let dir = dir.to_path_buf();
    let tmp = tmp_dir.to_path_buf();
    let project_id = manifest.project.id.clone();
    let next = move || {
        let dir = dir.clone();
        let tmp = tmp.clone();
        let project_id = project_id.clone();
        let item = plan.pop();
        async move {
            let Some(item) = item else {
                return Ok(None);
            };
            let spool = tmp.join(format!("pack-{}.tar", uuid::Uuid::new_v4().simple()));
            let spool_c = spool.clone();
            let entry = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
                let result = match item {
                    PlanItem::Project { entry } => {
                        tree::pack_tree_tar(&dir.join(PROJECT_DIR), &project_id, &spool_c).map(|_| entry)
                    }
                    PlanItem::Volume { entry, dir_rel } => {
                        tree::pack_tree_tar(&dir.join(&dir_rel), "volume", &spool_c).map(|_| entry)
                    }
                    PlanItem::Image { entry, manifest_digest } => {
                        oci::write_image_bundle_tar(&dir.join(IMAGES_DIR), &manifest_digest, &spool_c).map(|_| entry)
                    }
                };
                if result.is_err() {
                    let _ = std::fs::remove_file(&spool_c);
                }
                result
            })
            .await??;
            Ok(Some((entry, spool)))
        }
    };
    bundle::write_bundle(out_path, manifest_json.to_vec(), next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy_engine::manifest::{
        ExportFlags, ExportImage, ExportPayload, ExportProject, ExportSource, ExportVolume,
    };

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("l8b-export-dir-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(images: Vec<ExportImage>, payloads: Vec<ExportPayload>) -> ExportManifest {
        ExportManifest {
            format: crate::copy_engine::manifest::MANIFEST_FORMAT.to_string(),
            version: crate::copy_engine::manifest::MANIFEST_VERSION,
            created_at: 1,
            source: ExportSource { master_version: "t".into(), node_id: "local".into(), architecture: None },
            project: ExportProject {
                id: "app".into(),
                name: None,
                description: None,
                is_background: false,
                image: None,
                internal_port: None,
                cmd: None,
                memory_limit_mb: None,
                cpu_limit: None,
                auto_stop_enabled: true,
                auto_stop_timeout_mins: 15,
                auto_start_enabled: false,
                allow_raw_ports: false,
                allow_docker_access: false,
                volumes: None,
                deploy_type: Some("compose".into()),
                custom_domain: None,
            },
            services: vec![],
            volumes: vec![ExportVolume {
                scoped_name: "litebin_app_data".into(),
                service_name: "db".into(),
                container_path: None,
            }],
            images,
            routes: vec![],
            capabilities: vec![],
            payloads,
            flags: ExportFlags { include_env: true, include_volumes: true, include_images: true },
        }
    }

    type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

    async fn collect_entries(path: &Path, tmp_dir: &Path) -> Vec<(String, Vec<u8>)> {
        let seen: Seen = Default::default();
        let seen_c = seen.clone();
        bundle::iterate_entries(path, tmp_dir, move |name, spool| {
            let seen = seen_c.clone();
            async move {
                let bytes = std::fs::read(&spool).unwrap_or_default();
                let _ = std::fs::remove_file(&spool);
                seen.lock().unwrap().push((name, bytes));
                Ok(())
            }
        })
        .await
        .unwrap();
        seen.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn packs_directory_into_importable_bundle() {
        let dir = tmp();
        let export_dir = dir.join("app");
        std::fs::create_dir_all(export_dir.join("project")).unwrap();
        std::fs::write(export_dir.join("project/compose.yaml"), "services: {}\n").unwrap();
        let vol_dir = export_dir.join("volumes/litebin_app_data");
        std::fs::create_dir_all(&vol_dir).unwrap();
        std::fs::write(vol_dir.join("data.bin"), b"rows").unwrap();

        // An image captured into the layout from a tiny synthetic save archive.
        let images = export_dir.join("images");
        oci::ensure_layout(&images).unwrap();
        let save = dir.join("save.tar");
        {
            let layer = {
                let mut b = tar::Builder::new(Vec::new());
                let mut h = tar::Header::new_gnu();
                h.set_size(3);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, "f.txt", &b"abc"[..]).unwrap();
                b.into_inner().unwrap()
            };
            let diff = format!("sha256:{}", hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&layer)));
            let config = serde_json::to_vec(&serde_json::json!({ "rootfs": { "diff_ids": [diff] } })).unwrap();
            let cfg_hex = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&config));
            let dman = serde_json::json!([{ "Config": format!("{cfg_hex}.json"), "RepoTags": null, "Layers": ["l0/layer.tar"] }]);
            let mut b = tar::Builder::new(std::fs::File::create(&save).unwrap());
            for (name, data) in [
                ("manifest.json".to_string(), serde_json::to_vec(&dman).unwrap()),
                (format!("{cfg_hex}.json"), config.clone()),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, name, data.as_slice()).unwrap();
            }
            let mut h = tar::Header::new_gnu();
            h.set_size(layer.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "l0/layer.tar", layer.as_slice()).unwrap();
            b.finish().unwrap();
        }
        let cap = oci::capture_image_sync(&save, "sha256:img", &images).unwrap();

        let payloads = vec![
            ExportPayload {
                name: "project.tar".into(),
                kind: "project".into(),
                dir: Some("project".into()),
                sha256: tree::tree_hash(&export_dir.join("project")).unwrap().0,
                size_bytes: 13,
            },
            ExportPayload {
                name: "volumes/litebin_app_data.tar".into(),
                kind: "volume".into(),
                dir: Some("volumes/litebin_app_data".into()),
                sha256: tree::tree_hash(&vol_dir).unwrap().0,
                size_bytes: 4,
            },
        ];
        let m = manifest(
            vec![ExportImage {
                r#ref: "sha256:img".into(),
                file: Some("images/sha256-img.tar".into()),
                layers: cap.layers.clone(),
                manifest_digest: Some(cap.manifest_digest.clone()),
            }],
            payloads,
        );
        let manifest_json = serde_json::to_vec(&m).unwrap();
        write_manifest_files(&export_dir, &manifest_json).unwrap();
        write_last_ok(&export_dir).unwrap();

        let out = dir.join("app-20260101-000000.l8b.tar.gz");
        pack_bundle_from_dir(&export_dir, &m, &manifest_json, &out, &dir.join("tmp")).await.unwrap();

        let read_back = bundle::read_manifest(&out).await.unwrap();
        assert_eq!(read_back.project.id, "app");
        assert_eq!(read_back.version, 3);

        let entries = collect_entries(&out, &dir.join("tmp2")).await;
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["project.tar", "volumes/litebin_app_data.tar", "images/sha256-img.tar"]);

        // project.tar carries the `{project_id}/` prefix the import reroot expects.
        let mut archive = tar::Archive::new(std::io::Cursor::new(entries[0].1.clone()));
        let paths: Vec<String> =
            archive.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned()).collect();
        assert!(paths.iter().any(|p| p == "app/compose.yaml"), "paths: {paths:?}");

        // volume tar entries sit under `volume/` (import extracts at `/`).
        let mut archive = tar::Archive::new(std::io::Cursor::new(entries[1].1.clone()));
        let paths: Vec<String> =
            archive.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned()).collect();
        assert!(paths.iter().any(|p| p == "volume/data.bin"), "paths: {paths:?}");

        std::fs::remove_dir_all(&dir).ok();
    }
}
