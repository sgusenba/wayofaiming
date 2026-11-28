//! Update check and self-update from GitHub releases.
//!
//! At startup a background thread asks the GitHub API for the latest
//! release of this repository. If its tag (`vX.Y.Z`) is newer than the
//! running version, the release asset `wayofaiming.exe` is downloaded,
//! checked against `wayofaiming.exe.sha256` and swapped in for the running
//! exe. Windows does not allow overwriting a running exe but does allow
//! renaming it, so the old one becomes `wayofaiming.exe.old` and is deleted
//! on the next start. The new version runs after a restart.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use wayofaiming_core::version::Version;

use crate::Event;

const EXE_ASSET: &str = "wayofaiming.exe";
const SHA_ASSET: &str = "wayofaiming.exe.sha256";
/// Upper bound for the download; the exe is a few MB.
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;

/// What the updater is doing, shown in the side panel.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// A newer release exists but was not installed (auto-update off, or
    /// this build cannot replace itself).
    Available { version: String, url: String },
    Downloading { version: String },
    /// Installed; takes effect after a restart.
    Installed { version: String },
    Failed(String),
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

pub fn current_version() -> Version {
    env!("CARGO_PKG_VERSION").parse().expect("crate version is MAJOR.MINOR.PATCH")
}

/// Only the Windows release exe replaces itself: a debug build lives in
/// `target/` and the release assets are Windows binaries.
pub fn can_self_update() -> bool {
    cfg!(windows) && !cfg!(debug_assertions)
}

/// `https://api.github.com/repos/<owner>/<repo>/releases/latest`, from the
/// `repository` field in Cargo.toml.
fn latest_release_url() -> String {
    let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/').trim_end_matches(".git");
    let path = repo.trim_start_matches("https://github.com/");
    format!("https://api.github.com/repos/{path}/releases/latest")
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .user_agent(concat!("wayofaiming/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// Removes the exe left behind by a previous update. Fails silently while
/// the old process is still running; it is retried on the next start.
pub fn cleanup_old_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = fs::remove_file(old_path(&exe));
    }
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
}

fn new_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.new")
}

/// Checks for a newer release in the background and, if `install` is set
/// and this build can replace itself, installs it. Progress arrives as
/// [`Event::Update`].
pub fn spawn(install: bool, tx: Sender<Event>, repaint: impl Fn() + Send + 'static) {
    thread::Builder::new()
        .name("update".into())
        .spawn(move || {
            let send = |s: UpdateState| {
                let _ = tx.send(Event::Update(s));
                repaint();
            };
            send(UpdateState::Checking);
            let result = run(install && can_self_update(), &send);
            send(result.unwrap_or_else(|e| UpdateState::Failed(format!("{e:#}"))));
        })
        .expect("spawn update thread");
}

fn run(install: bool, send: &dyn Fn(UpdateState)) -> Result<UpdateState> {
    let agent = agent();
    let mut resp = match agent.get(latest_release_url()).header("Accept", "application/vnd.github+json").call() {
        // No release published yet.
        Err(ureq::Error::StatusCode(404)) => return Ok(UpdateState::UpToDate),
        r => r.context("update check")?,
    };
    let release: Release = resp.body_mut().read_json().context("reading release info")?;
    let latest: Version = release.tag_name.parse().map_err(|e| anyhow!("release tag: {e}"))?;
    if !latest.is_newer_than(&current_version()) {
        return Ok(UpdateState::UpToDate);
    }
    let version = latest.to_string();
    if !install {
        return Ok(UpdateState::Available { version, url: release.html_url });
    }

    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.clone())
            .ok_or_else(|| anyhow!("release {} has no {name}", release.tag_name))
    };
    let exe_url = asset(EXE_ASSET)?;
    let sha_url = asset(SHA_ASSET)?;

    send(UpdateState::Downloading { version: version.clone() });
    let expected = agent.get(&sha_url).call().context("downloading checksum")?.body_mut().read_to_string()?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    let bytes = agent
        .get(&exe_url)
        .call()
        .context("downloading update")?
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()
        .context("downloading update")?;
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        bail!("downloaded update is corrupt (checksum mismatch)");
    }

    let exe = std::env::current_exe().context("locating the running exe")?;
    replace_exe(&exe, &bytes)?;
    Ok(UpdateState::Installed { version })
}

/// Writes `bytes` as the new exe: running exe -> `.old`, new file -> exe.
fn replace_exe(exe: &Path, bytes: &[u8]) -> Result<()> {
    let new = new_path(exe);
    let old = old_path(exe);
    fs::write(&new, bytes).with_context(|| format!("writing {} (no write permission for the program folder?)", new.display()))?;
    let _ = fs::remove_file(&old);
    if let Err(e) = fs::rename(exe, &old) {
        let _ = fs::remove_file(&new);
        return Err(e).context("moving the running exe aside");
    }
    if let Err(e) = fs::rename(&new, exe) {
        // Put the old exe back so the program still starts.
        let _ = fs::rename(&old, exe);
        let _ = fs::remove_file(&new);
        return Err(e).context("installing the new exe");
    }
    Ok(())
}

/// Starts the (updated) exe again with the same arguments.
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_url_points_at_this_repo() {
        assert_eq!(latest_release_url(), "https://api.github.com/repos/sgusenba/wayofaiming/releases/latest");
    }

    #[test]
    fn replace_keeps_old_exe_aside() {
        let dir = std::env::temp_dir().join(format!("wayofaiming-update-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("wayofaiming.exe");
        fs::write(&exe, b"old").unwrap();
        replace_exe(&exe, b"new").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(old_path(&exe)).unwrap(), b"old");
        assert!(!new_path(&exe).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_github_release() {
        let json = r#"{"tag_name":"v0.1.7","html_url":"https://x","assets":[{"name":"wayofaiming.exe","browser_download_url":"https://d","size":1}],"other":1}"#;
        let r: Release = serde_json::from_str(json).unwrap();
        assert_eq!(r.tag_name, "v0.1.7");
        assert_eq!(r.assets[0].name, EXE_ASSET);
    }
}
