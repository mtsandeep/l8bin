//! Local filesystem helpers.

use std::path::{Path, PathBuf};

/// First file called `name` anywhere under `dir`, depth-first.
pub(crate) fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().map(|found| found == name).unwrap_or(false) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file(&path, name)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_file_descends_and_reports_a_miss() {
        let dir = std::env::temp_dir().join(format!("l8b-find-file-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/tool"), b"").unwrap();

        assert_eq!(find_file(&dir, "tool"), Some(dir.join("a/b/tool")));
        assert_eq!(find_file(&dir, "missing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
