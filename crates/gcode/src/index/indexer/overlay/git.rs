use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context as _;
use wait_timeout::ChildExt;

const GIT_STATUS_TIMEOUT_ENV: &str = "GCODE_GIT_STATUS_TIMEOUT_SECS";
pub(super) const DEFAULT_GIT_STATUS_TIMEOUT_SECS: u64 = 5;

/// Paths the overlay changed since the base commit its pins were taken at: its
/// working-tree changes plus every path its HEAD touches since that base. A
/// path the parent changed and the overlay merged still counts, because the
/// overlay's HEAD changed it relative to the pinned content.
pub(super) fn overlay_divergent_relative_paths(
    root_path: &Path,
    base_commit: &str,
) -> anyhow::Result<HashSet<String>> {
    let mut paths = git_status_relative_paths(root_path)?;
    paths.extend(git_diff_relative_paths(root_path, base_commit)?);
    Ok(paths)
}

fn git_diff_relative_paths(root_path: &Path, base: &str) -> anyhow::Result<HashSet<String>> {
    let stdout = run_git_with_timeout(
        root_path,
        &["diff", "--name-only", "-z", "--no-renames", base, "HEAD"],
    )?;
    Ok(stdout
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

fn git_status_relative_paths(root_path: &Path) -> anyhow::Result<HashSet<String>> {
    let stdout = run_git_with_timeout(
        root_path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    )?;

    let mut paths = HashSet::new();
    // Porcelain v1 `-z` entries are NUL-delimited records with two status
    // bytes, a separating space, then the changed path.
    for entry in stdout.split(|b| *b == 0) {
        if !is_porcelain_status_entry(entry) {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if !path.is_empty() {
            paths.insert(path);
        }
    }
    Ok(paths)
}

/// Run `git -C root_path <args>` under the overlay git timeout, returning its
/// stdout. Kills the child on timeout and reports git's stderr on failure.
fn run_git_with_timeout(root_path: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let verb = args.first().copied().unwrap_or("git");
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root_path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git {verb}"))?;
    let timeout = git_status_timeout();
    let output = match child.wait_timeout(timeout)? {
        Some(_) => child.wait_with_output()?,
        None => {
            let _ = child.kill();
            let output = child.wait_with_output()?;
            let stderr = compact_stderr(&output.stderr);
            if stderr.is_empty() {
                anyhow::bail!("git {verb} timed out after {}ms", timeout.as_millis());
            }
            anyhow::bail!(
                "git {verb} timed out after {}ms: {stderr}",
                timeout.as_millis()
            );
        }
    };
    if !output.status.success() {
        let stderr = compact_stderr(&output.stderr);
        if stderr.is_empty() {
            anyhow::bail!("git {verb} failed");
        }
        anyhow::bail!("git {verb} failed: {stderr}");
    }
    Ok(output.stdout)
}

pub(super) fn git_status_timeout() -> Duration {
    // Large repos can make `git status --porcelain -z` slow; set
    // GCODE_GIT_STATUS_TIMEOUT_SECS to raise this timeout for overlay indexing.
    let Some(raw) = std::env::var_os(GIT_STATUS_TIMEOUT_ENV) else {
        return Duration::from_secs(DEFAULT_GIT_STATUS_TIMEOUT_SECS);
    };
    let raw = raw.to_string_lossy();
    match raw.trim().parse::<u64>() {
        Ok(seconds) if seconds > 0 => Duration::from_secs(seconds),
        _ => {
            eprintln!(
                "Warning: invalid {GIT_STATUS_TIMEOUT_ENV}={raw:?}; using default {DEFAULT_GIT_STATUS_TIMEOUT_SECS}s"
            );
            Duration::from_secs(DEFAULT_GIT_STATUS_TIMEOUT_SECS)
        }
    }
}

fn compact_stderr(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_porcelain_status_entry(entry: &[u8]) -> bool {
    entry.len() >= 4
        && valid_porcelain_status_byte(entry[0])
        && valid_porcelain_status_byte(entry[1])
        && entry[2] == b' '
}

pub(super) fn valid_porcelain_status_byte(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'M' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?' | b'!'
    )
}
