//! Release version comparison and GitHub Releases lookup (stable channel).

use serde::{Deserialize, Serialize};

pub const REPO: &str = "mtsandeep/l8bin";
pub const RELEASES_URL: &str = "https://github.com/mtsandeep/l8bin/releases";
pub const RELEASES_DOWNLOAD_BASE: &str = "https://github.com/mtsandeep/l8bin/releases/download";
pub const GITHUB_LATEST_RELEASE_URL: &str = "https://api.github.com/repos/mtsandeep/l8bin/releases/latest";
pub const INSTALL_URL: &str = "https://l8b.in";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatestRelease {
    pub tag: String,
    pub version: String,
    pub html_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
}

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches('v');
    if trimmed.is_empty() {
        return None;
    }
    let (core, has_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, has_pre))
}

/// True when `latest` is a stable release strictly newer than `current`.
/// Pre-release `latest` values always return `false` (stable channel only).
pub fn is_newer_stable(current: &str, latest: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver_tuple(current) else {
        return false;
    };
    let Some((l_maj, l_min, l_pat, l_pre)) = parse_semver_tuple(latest) else {
        return false;
    };
    if l_pre {
        return false;
    }
    (l_maj, l_min, l_pat) > (c_maj, c_min, c_pat) || ((l_maj, l_min, l_pat) == (c_maj, c_min, c_pat) && c_pre)
}

/// Fetch the latest stable GitHub release for `mtsandeep/l8bin`.
pub async fn fetch_latest_stable_release(client: &reqwest::Client) -> anyhow::Result<LatestRelease> {
    let resp = client
        .get(GITHUB_LATEST_RELEASE_URL)
        .header(reqwest::header::USER_AGENT, concat!("litebin/", env!("CARGO_PKG_VERSION")))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("GitHub releases API returned {}", resp.status());
    }

    let gh: GithubReleaseResponse = resp.json().await?;
    if gh.draft || gh.prerelease {
        anyhow::bail!("latest release '{}' is not a stable release", gh.tag_name);
    }

    let version = gh.tag_name.trim().trim_start_matches('v').to_string();
    Ok(LatestRelease { tag: gh.tag_name, version, html_url: gh.html_url })
}

#[cfg(test)]
mod tests {
    use super::is_newer_stable;

    #[test]
    fn stable_newer_than_older_stable() {
        assert!(is_newer_stable("0.4.31", "v0.4.32"));
        assert!(is_newer_stable("v0.4.31", "0.5.0"));
        assert!(!is_newer_stable("0.4.32", "v0.4.32"));
        assert!(!is_newer_stable("0.4.33", "v0.4.32"));
    }

    #[test]
    fn handles_prerelease_current_against_stable_latest() {
        assert!(!is_newer_stable("0.4.32-beta.1", "v0.4.31"));
        assert!(is_newer_stable("0.4.32-beta.1", "v0.4.32"));
        assert!(!is_newer_stable("0.4.31", "v0.4.32-beta.1"));
    }
}
