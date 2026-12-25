//! Export-directory payloads: tar files ↔ directory trees, canonical tree hashing.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

/// Single path component for a Docker name (volume name, image ref).
pub fn slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() { "item".to_string() } else { trimmed.chars().take(120).collect() }
}

fn normalized(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix("./").unwrap_or(&raw).to_string()
}

/// Unpack a transfer tar into `dest`, stripping the leading `prefix` component.
/// `.env.l8bin` is always dropped at the top level; `include_env = Some(false)` drops other `.env*` files too.
pub fn unpack_tar_file(tar_path: &Path, dest: &Path, prefix: &str, include_env: Option<bool>) -> anyhow::Result<u64> {
    #[cfg(unix)]
    struct DirMode {
        path: PathBuf,
        owner: Option<(u32, u32)>,
        mode: Option<u32>,
    }

    let mut archive = tar::Archive::new(std::fs::File::open(tar_path)?);
    std::fs::create_dir_all(dest)?;
    let mut written: u64 = 0;
    #[cfg(unix)]
    let mut dir_modes: Vec<DirMode> = Vec::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let name = normalized(&path);
        let components: Vec<Component> = Path::new(&name).components().collect();
        let Some(Component::Normal(first)) = components.first() else {
            anyhow::bail!("tar entry '{name}' has no top-level component");
        };
        if first.to_string_lossy() != prefix {
            anyhow::bail!("tar entry '{name}' is outside '{prefix}/'");
        }
        let rest: PathBuf = components[1..].iter().collect();
        if rest.as_os_str().is_empty() {
            continue;
        }
        if rest.components().any(|c| !matches!(c, Component::Normal(_))) {
            anyhow::bail!("tar entry '{name}' escapes the tree");
        }
        if rest.components().count() == 1 {
            let leaf = rest.to_string_lossy();
            if leaf == ".env.l8bin" || (include_env == Some(false) && leaf.starts_with(".env")) {
                continue;
            }
        }
        let target = dest.join(&rest);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            std::fs::create_dir_all(&target)?;
            #[cfg(unix)]
            dir_modes.push(DirMode {
                path: target,
                owner: header_owner(entry.header()),
                mode: header_mode(entry.header()),
            });
            continue;
        }
        if entry_type.is_symlink() {
            #[cfg(unix)]
            if let Some(link) = entry.link_name()? {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let _ = std::fs::remove_file(&target);
                std::os::unix::fs::symlink(link.as_ref(), &target)?;
            }
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&target)?;
        written += std::io::copy(&mut entry, &mut out)?;
        #[cfg(unix)]
        {
            // chown before chmod: chown clears setuid/sgid, so the header mode must win.
            if let Some((uid, gid)) = header_owner(entry.header()) {
                let _ = std::os::unix::fs::chown(&target, Some(uid), Some(gid));
            }
            if let Some(mode) = header_mode(entry.header()) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o7777));
            }
        }
    }
    // Directory modes last: a read-only dir must not block writing its children first.
    #[cfg(unix)]
    for DirMode { path: dir, owner, mode } in dir_modes.into_iter().rev() {
        if let Some((uid, gid)) = owner {
            let _ = std::os::unix::fs::chown(&dir, Some(uid), Some(gid));
        }
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode & 0o7777));
        }
    }
    Ok(written)
}

#[cfg(unix)]
pub(crate) fn header_owner(header: &tar::Header) -> Option<(u32, u32)> {
    let uid = u32::try_from(header.uid().ok()?).ok()?;
    let gid = u32::try_from(header.gid().ok()?).ok()?;
    Some((uid, gid))
}

#[cfg(unix)]
fn header_mode(header: &tar::Header) -> Option<u32> {
    header.mode().ok()
}

/// Pack a directory tree into a tar file with every entry under `prefix/`.
pub fn pack_tree_tar(dir: &Path, prefix: &str, out_path: &Path) -> anyhow::Result<()> {
    if !dir.is_dir() {
        anyhow::bail!("missing directory {}", dir.display());
    }
    let mut builder = tar::Builder::new(std::fs::File::create(out_path)?);
    builder.sparse(false);
    builder.follow_symlinks(false);
    builder.append_dir(Path::new(prefix), dir)?;
    let mut entries = Vec::new();
    collect_entries(dir, Path::new(""), &mut entries)?;
    for rel in entries {
        let source = dir.join(&rel);
        let archived = Path::new(prefix).join(&rel);
        builder.append_path_with_name(&source, &archived)?;
    }
    builder.finish()?;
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

/// Canonical content hash of a directory tree, independent of entry order and mtimes.
pub fn tree_hash(dir: &Path) -> anyhow::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut entries = Vec::new();
    collect_entries(dir, Path::new(""), &mut entries)?;
    for rel in entries {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let full = dir.join(&rel);
        let meta = std::fs::symlink_metadata(&full)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&full)?;
            hasher.update(format!("l {rel_str} {}\n", target.to_string_lossy()).as_bytes());
        } else if meta.is_dir() {
            hasher.update(format!("d {rel_str}\n").as_bytes());
        } else if meta.is_file() {
            let digest = file_sha256(&full)?;
            total += meta.len();
            hasher.update(format!("f {rel_str} {} {digest}\n", meta.len()).as_bytes());
        }
    }
    Ok((hex::encode(hasher.finalize()), total))
}

pub(crate) fn file_sha256(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("l8b-tree-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_tar(path: &Path, entries: &[(&str, &[u8])]) {
        let mut builder = tar::Builder::new(std::fs::File::create(path).unwrap());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.finish().unwrap();
    }

    #[test]
    fn slug_is_a_safe_component() {
        assert_eq!(slug("litebin_app_data"), "litebin_app_data");
        assert_eq!(slug("sha256:abc+/x"), "sha256-abc--x");
        assert_eq!(slug(".."), "item");
    }

    #[test]
    fn unpack_strips_prefix_and_filters_env() {
        let dir = tmp();
        let tar = dir.join("p.tar");
        write_tar(
            &tar,
            &[
                ("app/compose.yaml", b"services: {}\n"),
                ("app/.env", b"SECRET=1"),
                ("app/.env.l8bin", b"SECRET=1"),
                ("app/data/blob.bin", b"payload"),
            ],
        );

        let dest = dir.join("out");
        let n = unpack_tar_file(&tar, &dest, "app", Some(false)).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("compose.yaml")).unwrap(), "services: {}\n");
        assert_eq!(std::fs::read(dest.join("data/blob.bin")).unwrap(), b"payload");
        assert!(!dest.join(".env").exists());
        assert!(!dest.join(".env.l8bin").exists());
        assert_eq!(n, 13 + 7);

        let dest2 = dir.join("out2");
        unpack_tar_file(&tar, &dest2, "app", Some(true)).unwrap();
        assert!(dest2.join(".env").exists(), "include_env keeps .env");
        assert!(!dest2.join(".env.l8bin").exists(), ".env.l8bin is always dropped");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unpack_rejects_entries_outside_prefix() {
        let dir = tmp();
        let tar = dir.join("evil.tar");
        write_tar(&tar, &[("other/file", b"x")]);
        assert!(unpack_tar_file(&tar, &dir.join("out"), "app", None).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pack_tree_round_trips_with_prefix() {
        let dir = tmp();
        let tree = dir.join("project");
        std::fs::create_dir_all(tree.join("data")).unwrap();
        std::fs::write(tree.join("compose.yaml"), "services: {}\n").unwrap();
        std::fs::write(tree.join("data/x.bin"), "xyz").unwrap();

        let out = dir.join("p.tar");
        pack_tree_tar(&tree, "app", &out).unwrap();

        let back = dir.join("back");
        unpack_tar_file(&out, &back, "app", None).unwrap();
        assert_eq!(std::fs::read_to_string(back.join("compose.yaml")).unwrap(), "services: {}\n");
        assert_eq!(std::fs::read_to_string(back.join("data/x.bin")).unwrap(), "xyz");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tree_hash_ignores_mtime_and_tracks_content() {
        let dir = tmp();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(b.join("sub")).unwrap();
        std::fs::write(a.join("f.txt"), "one").unwrap();
        std::fs::write(a.join("sub/g.txt"), "two").unwrap();
        std::fs::write(b.join("sub/g.txt"), "two").unwrap();
        std::fs::write(b.join("f.txt"), "one").unwrap();

        let (ha, sa) = tree_hash(&a).unwrap();
        let (hb, sb) = tree_hash(&b).unwrap();
        assert_eq!(ha, hb, "hash is order/mtime independent");
        assert_eq!(sa, 6);
        assert_eq!(sb, 6);

        std::fs::write(b.join("f.txt"), "ONE").unwrap();
        let (hc, _) = tree_hash(&b).unwrap();
        assert_ne!(ha, hc);

        std::fs::remove_dir_all(&dir).ok();
    }
}
