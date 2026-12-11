//! `ctxq upgrade`: reinstalls the binary in place with the official installer
//! (same checksum verification as the one-liner), then restarts what runs the
//! old one: a systemd user unit named `ctxq`, else this workspace's daemon
//! (the next `search` starts it again).

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

const INSTALLER: &str = "https://ctxq.dev/install.sh";
const LATEST: &str = "https://api.github.com/repos/kerbart/ctxq/releases/latest";

/// Tag of the latest GitHub release (`v3.1.0`), None when unreachable.
fn latest_tag() -> Option<String> {
    let out = Command::new("curl")
        .args(["-fsSL", "-m", "10", "-H", "Accept: application/vnd.github+json", LATEST])
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v["tag_name"].as_str().map(str::to_string)
}

/// `v3.1.0` → [3, 1, 0] (a suffix such as `-rc1` is ignored).
fn parts(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

/// `v3.1.0` and `3.1.0` name the same release.
fn same_version(tag: &str, current: &str) -> bool {
    parts(tag) == parts(current)
}

/// The release is older than the running binary (a local build ahead of it).
fn behind(tag: &str, current: &str) -> bool {
    parts(tag) < parts(current)
}

fn version_of(bin: &Path) -> String {
    Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

pub fn run_upgrade(target: Option<&Path>, version: Option<&str>) -> Result<()> {
    let exe = std::env::current_exe().context("locating the running binary")?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let bindir = exe.parent().context("binary has no parent directory")?;
    let before = version_of(&exe);
    eprintln!("ctxq: {before} at {}", exe.display());
    // Ask before downloading: reinstalling the same release is wasted work, and
    // it swaps the file under a running daemon for nothing.
    let current = env!("CARGO_PKG_VERSION");
    let wanted = match version {
        Some(v) => Some(v.to_string()),
        None => latest_tag(),
    };
    match &wanted {
        Some(tag) if same_version(tag, current) => {
            eprintln!("ctxq: already up to date (v{current})");
            return Ok(());
        }
        Some(tag) if version.is_none() && behind(tag, current) => {
            eprintln!("ctxq: v{current} is newer than the latest release ({tag}); nothing to do (use --version to pin one)");
            return Ok(());
        }
        Some(tag) => eprintln!("ctxq: v{current} → {tag}"),
        None => eprintln!("ctxq: latest release unknown (offline?), running the installer anyway"),
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("curl -fsSL {INSTALLER} | sh"))
        .env("CTXQ_BINDIR", bindir);
    if let Some(v) = version {
        cmd.env("CTXQ_VERSION", v);
    }
    let status = cmd.status().context("running the installer (needs sh and curl)")?;
    if !status.success() {
        bail!("installer failed ({status}); the previous binary is untouched");
    }
    let after = version_of(&exe);
    if after == before {
        eprintln!("ctxq: already up to date ({after})");
        return Ok(());
    }
    eprintln!("ctxq: {before} → {after}");
    // A long-running daemon keeps the old code in memory until restarted.
    let unit = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "ctxq.service"])
        .status()
        .is_ok_and(|s| s.success());
    if unit {
        let ok = Command::new("systemctl")
            .args(["--user", "restart", "ctxq.service"])
            .status()
            .is_ok_and(|s| s.success());
        eprintln!("ctxq: systemd unit ctxq.service {}", if ok { "restarted" } else { "could not be restarted: run `systemctl --user restart ctxq`" });
    } else if Command::new(&exe)
        .args(target.map(|p| vec!["--path".into(), p.display().to_string()]).unwrap_or_default())
        .args(["daemon", "--stop"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("ctxq: daemon stopped, the next search starts the new one");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn same_version_ignores_the_v() {
        assert!(super::same_version("v3.1.0", "3.1.0"));
        assert!(!super::same_version("v3.1.1", "3.1.0"));
        assert!(super::behind("v3.1.0", "3.1.1"));
        assert!(!super::behind("v3.2.0", "3.1.9"));
        assert!(super::behind("v3.0.10", "3.1.0"));
    }
}
