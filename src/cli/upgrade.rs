//! `ctxq upgrade`: reinstalls the binary in place with the official installer
//! (same checksum verification as the one-liner), then restarts what runs the
//! old one: a systemd user unit named `ctxq`, else this workspace's daemon
//! (the next `search` starts it again).

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

const INSTALLER: &str = "https://ctxq.dev/install.sh";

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
