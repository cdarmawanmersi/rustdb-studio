//! Update check: is there a newer release on GitHub? If so, download its installer and start it.
//!
//! Releases come from `.github/workflows/release.yml` (a `vX.Y.Z` tag builds `*-setup.exe`).
//! The GitHub API only shows releases of *public* repositories to the app; for a private repository
//! the check quietly reports "unavailable".

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Where releases are published (owner/name). `RUSTDB_UPDATE_REPO` overrides it (forks, testing).
pub const REPO: &str = "cdarmawanmersi/rustdb-studio";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "rustdb-studio-updater";

pub fn repo() -> String {
    std::env::var("RUSTDB_UPDATE_REPO").unwrap_or_else(|_| REPO.into())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// "0.1.3" (without the "v").
    pub version: String,
    pub notes: String,
    /// The release page on GitHub.
    pub page: String,
    /// The Windows installer: (download url, file name, size in bytes).
    pub installer: Option<(String, String, u64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    UpToDate,
    Newer(Release),
    /// Couldn't tell (offline, private repository, no release yet…).
    Unavailable(String),
}

/// "v1.2.3" / "1.2.3-beta" → [1, 2, 3]. Missing parts count as 0.
pub fn parse_version(s: &str) -> Option<Vec<u64>> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// Is `latest` a newer version than `current`?
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(mut a), Some(mut b)) => {
            let n = a.len().max(b.len());
            a.resize(n, 0);
            b.resize(n, 0);
            a > b
        }
        _ => false,
    }
}

/// Read GitHub's "latest release" answer.
pub fn parse_release(json: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
    let tag = v.get("tag_name").and_then(|t| t.as_str()).ok_or("the release has no version tag")?;
    let installer = v.get("assets").and_then(|a| a.as_array()).and_then(|assets| {
        assets.iter().find_map(|a| {
            let name = a.get("name")?.as_str()?;
            name.to_lowercase().ends_with("-setup.exe").then(|| {
                (
                    a.get("browser_download_url").and_then(|u| u.as_str()).unwrap_or_default().to_string(),
                    name.to_string(),
                    a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                )
            })
        })
    });
    Ok(Release {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        notes: v.get("body").and_then(|b| b.as_str()).unwrap_or_default().to_string(),
        page: v.get("html_url").and_then(|u| u.as_str()).unwrap_or_default().to_string(),
        installer,
    })
}

/// Decide what to tell the person from a release and the running version.
pub fn decide(release: Release, current: &str) -> Check {
    if is_newer(&release.version, current) {
        Check::Newer(release)
    } else {
        Check::UpToDate
    }
}

/// Ask GitHub for the newest release (blocking: call from a background thread).
pub fn check() -> Check {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let resp = ureq::get(&url)
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call();
    match resp {
        Ok(mut r) => match r.body_mut().read_to_string() {
            Ok(body) => match parse_release(&body) {
                Ok(rel) => decide(rel, CURRENT),
                Err(e) => Check::Unavailable(e),
            },
            Err(e) => Check::Unavailable(e.to_string()),
        },
        Err(ureq::Error::StatusCode(404)) => Check::Unavailable(
            "No public release found. If the GitHub repository is private, the app can't see its releases.".into(),
        ),
        Err(e) => Check::Unavailable(format!("couldn't reach GitHub ({e})")),
    }
}

/// Download progress shared with the window: bytes done, total, stop flag.
#[derive(Clone, Default)]
pub struct Progress {
    pub done: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
}

/// Download the installer into the temp folder (blocking). Returns its path.
pub fn download(url: &str, name: &str, p: &Progress) -> Result<PathBuf, String> {
    // Only GitHub download links are followed.
    if !url.starts_with("https://github.com/") && !url.starts_with("https://objects.githubusercontent.com/") {
        return Err("unexpected download address".into());
    }
    let dir = std::env::temp_dir().join("rustdb-studio-update");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(name.replace(['/', '\\'], "_"));
    let resp = ureq::get(url)
        .config()
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| format!("download failed: {e}"))?;
    if let Some(len) = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()) {
        p.total.store(len, Ordering::Relaxed);
    }
    let mut reader = resp.into_body().into_with_config().limit(500 * 1024 * 1024).reader();
    let part = path.with_extension("part");
    let mut file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if p.cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(&part);
            return Err("Download cancelled.".into());
        }
        let n = reader.read(&mut buf).map_err(|e| format!("download failed: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        p.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    drop(file);
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_and_releases() {
        assert!(is_newer("v0.1.3", "0.1.2"));
        assert!(is_newer("0.2", "0.1.9"));
        assert!(is_newer("1.0.0", "0.9.12"));
        assert!(!is_newer("v0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.1", "0.1.2"));
        assert!(!is_newer("0.1.10", "0.1.10-beta"));
        assert!(!is_newer("nonsense", "0.1.2"));

        let json = r#"{"tag_name":"v0.1.3","html_url":"https://github.com/o/r/releases/tag/v0.1.3","body":"Fixes",
            "assets":[{"name":"rustdb-studio_0.1.3_x64_en-US.msi","browser_download_url":"https://github.com/o/r/a.msi","size":1},
                      {"name":"rustdb-studio_0.1.3_x64-setup.exe","browser_download_url":"https://github.com/o/r/s.exe","size":6700000}]}"#;
        let r = parse_release(json).unwrap();
        assert_eq!(r.version, "0.1.3");
        assert_eq!(r.installer, Some(("https://github.com/o/r/s.exe".into(), "rustdb-studio_0.1.3_x64-setup.exe".into(), 6_700_000)));
        assert!(matches!(decide(r.clone(), "0.1.2"), Check::Newer(_)));
        assert_eq!(decide(r, "0.1.3"), Check::UpToDate);
        assert!(parse_release("{}").is_err());
        // Downloads are only taken from GitHub.
        assert!(download("https://evil.example/x.exe", "x.exe", &Progress::default()).is_err());
    }
}
