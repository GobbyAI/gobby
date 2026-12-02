//! The managed sandbox runtime (SRT) every run home links to. The start proof restages SRT when
//! the sandbox is on, and a fresh home has no install, so without this the proof downloads the
//! runtime and runs `npm ci` (seconds, over the network) inside the restart route. The harness
//! installs it once into a home beside the built binaries, as gterm is built there once, and links
//! each run home's install root to it. The proof then only verifies the linked install.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{FullDaemonError, daemon_environment};

/// Links the run home to the shared install. A host with no `node` on the test's PATH stages
/// nothing: the installer needs node, and the proof refuses there with or without an install.
pub fn stage_srt(
    gdaemon: &Path,
    repo_root: &Path,
    python: &Path,
    home: &Path,
) -> Result<(), FullDaemonError> {
    let Some(node) = node_dir() else {
        return Ok(());
    };
    link_srt(&ensure_srt(gdaemon, repo_root, python, &node)?, home)
}

/// The directory holding the host's `node`, found on the test's own PATH.
fn node_dir() -> Option<PathBuf> {
    let output = Command::new("/usr/bin/which").arg("node").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let found = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    found.parent().map(Path::to_path_buf)
}

/// Installs or reuses the verified runtime under `<target>/gobby-test-srt-home` and returns its
/// install root. The checkout's own installer runs, with the host's node first on the daemon's
/// PATH: it reuses a verified copy under its install lock, so concurrent test processes install
/// at most once, and its pins stay the only ones.
fn ensure_srt(
    gdaemon: &Path,
    repo_root: &Path,
    python: &Path,
    node: &Path,
) -> Result<PathBuf, FullDaemonError> {
    let target = gdaemon.parent().and_then(Path::parent).ok_or_else(|| {
        FullDaemonError::Missing(format!("no target directory above {}", gdaemon.display()))
    })?;
    let shared = target.join("gobby-test-srt-home");
    fs::create_dir_all(&shared)
        .map_err(|error| FullDaemonError::Io(format!("create the shared SRT home: {error}")))?;
    let mut environment = daemon_environment(repo_root, python, &shared);
    for (name, value) in &mut environment {
        if name == "PATH" {
            let mut path = OsString::from(node);
            path.push(":");
            path.push(&*value);
            *value = path;
        }
    }
    let output = Command::new(python)
        .args([
            "-c",
            "from gobby.cli.install_setup_srt import install_srt_runtime; \
             print(install_srt_runtime().path)",
        ])
        .env_clear()
        .envs(environment)
        .current_dir(&shared)
        .output()
        .map_err(|error| FullDaemonError::Io(format!("run the SRT installer: {error}")))?;
    if !output.status.success() {
        return Err(FullDaemonError::Missing(format!(
            "the SRT installer failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let root = stdout.lines().last().map(str::trim).unwrap_or_default();
    if root.is_empty() {
        return Err(FullDaemonError::Missing(
            "the SRT installer printed no install root".into(),
        ));
    }
    Ok(PathBuf::from(root))
}

/// Links `<home>/tools/srt/<version>` to the shared install. The version is the shared install
/// root's own directory name, so no pin is repeated here.
fn link_srt(install: &Path, home: &Path) -> Result<(), FullDaemonError> {
    let version = install
        .file_name()
        .ok_or_else(|| FullDaemonError::Missing(format!("no version in {}", install.display())))?;
    let tools = home.join("tools").join("srt");
    fs::create_dir_all(&tools)
        .map_err(|error| FullDaemonError::Io(format!("create the home SRT directory: {error}")))?;
    symlink(install, &tools.join(version))
        .map_err(|error| FullDaemonError::Io(format!("link the shared SRT install: {error}")))
}

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(original, link)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn link_srt_points_the_home_install_root_at_the_shared_install() {
        let shared = tempfile::tempdir().expect("tempdir");
        let install = shared.path().join("tools").join("srt").join("9.9.9");
        fs::create_dir_all(&install).expect("create the shared install");
        let home = tempfile::tempdir().expect("tempdir");
        link_srt(&install, home.path()).expect("link the install");
        let root = home.path().join("tools").join("srt").join("9.9.9");
        assert_eq!(
            fs::read_link(&root).expect("the home install root is a link"),
            install,
            "the home's install root, named by the shared install's version, links to it"
        );
    }
}
