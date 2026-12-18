//! Launchable copies of `/bin/bash` for process-identity fixtures, and the directories
//! they are launched from.
//!
//! macOS kills an Apple binary run outside its trusted location, so a copy must be
//! re-signed ad hoc before it can be launched. Gatekeeper then scans each launched path,
//! sometimes seconds later, and syspolicyd crashes when that scan finds the path deleted.
//! So each copy is signed once per machine and `/bin/bash` version, kept in a per-user,
//! content-addressed pool and never rewritten or deleted; tests hard-link a pool entry to
//! the name they need. A directory holding a launched fixture comes from [`launch_dir`]:
//! it is kept after the test and removed by a later process once it is stale.

use std::path::Path;

use anyhow::{Context, Result};

const BASH: &str = "/bin/bash";

/// A directory to launch fixtures from. On macOS it is kept when dropped, so a late
/// Gatekeeper scan still finds every path launched from it; elsewhere it is removed.
pub struct LaunchDir {
    #[cfg(target_os = "macos")]
    path: std::path::PathBuf,
    #[cfg(not(target_os = "macos"))]
    dir: tempfile::TempDir,
}

impl LaunchDir {
    pub fn path(&self) -> &Path {
        #[cfg(target_os = "macos")]
        return &self.path;
        #[cfg(not(target_os = "macos"))]
        return self.dir.path();
    }
}

impl AsRef<Path> for LaunchDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

/// A fresh, empty directory for launched fixtures and their sockets. On macOS it lives at
/// `$TMPDIR/gobby-sb-<hash>/r/<pid>-<n>`, short enough for a control socket path.
pub fn launch_dir() -> Result<LaunchDir> {
    #[cfg(target_os = "macos")]
    let dir = pool::launch_dir().map(|path| LaunchDir { path });
    #[cfg(not(target_os = "macos"))]
    let dir = tempfile::tempdir()
        .map(|dir| LaunchDir { dir })
        .map_err(anyhow::Error::from);
    dir.context("create fixture launch directory")
}

/// Makes `dest` a launchable `/bin/bash` with an inode no other call in this process
/// receives. On macOS it is a hard link to a signed pool entry; elsewhere a plain copy.
pub fn link_signed_bash(dest: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let linked = pool::link(dest);
    #[cfg(not(target_os = "macos"))]
    let linked = std::fs::copy(BASH, dest)
        .map(drop)
        .map_err(anyhow::Error::from);
    linked.with_context(|| format!("place bash fixture at {}", dest.display()))
}

#[cfg(target_os = "macos")]
mod pool {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, Once, PoisonError};
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use sha2::{Digest, Sha256};

    use super::BASH;

    /// The next entry this process hands out, so each call gets its own inode.
    static NEXT_ENTRY: AtomicUsize = AtomicUsize::new(0);
    /// Serializes this process's cold-pool builds.
    static BUILD: Mutex<()> = Mutex::new(());
    /// The next launch directory this process creates.
    static NEXT_LAUNCH_DIR: AtomicUsize = AtomicUsize::new(0);
    /// Runs the stale launch directory sweep once per process.
    static SWEEP: Once = Once::new();
    /// A launch directory older than this, whose process is gone, is no longer scanned.
    const STALE_AFTER: Duration = Duration::from_secs(10 * 60);

    /// Creates `<pool>/r/<pid>-<n>`, after removing stale directories left by earlier runs.
    pub(super) fn launch_dir() -> Result<PathBuf> {
        let root = pool_dir()?.join("r");
        fs::create_dir_all(&root).context("create launch directory root")?;
        SWEEP.call_once(|| sweep(&root));
        // A directory left by an earlier process with this pid is skipped, never reused.
        loop {
            let index = NEXT_LAUNCH_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("{}-{index}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("create launch directory"),
            }
        }
    }

    /// Removes each launch directory whose process has exited and that has been untouched
    /// for [`STALE_AFTER`]. A failed removal leaves the directory for a later sweep.
    fn sweep(root: &Path) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        let own = std::process::id();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.split_once('-'))
                .and_then(|(pid, _)| pid.parse::<u32>().ok())
                .filter(|pid| *pid != own)
                .and_then(|pid| i32::try_from(pid).ok())
            else {
                continue;
            };
            let exited = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                == Err(nix::errno::Errno::ESRCH);
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > STALE_AFTER);
            if exited && stale {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(super) fn link(dest: &Path) -> Result<()> {
        let pool = pool_dir()?;
        // Entry 0 is the one signed copy; every other entry copies its signed bytes.
        let signed = entry(&pool, 0, Path::new(BASH))?;
        let index = NEXT_ENTRY.fetch_add(1, Ordering::Relaxed) + 1;
        fs::hard_link(entry(&pool, index, &signed)?, dest)?;
        Ok(())
    }

    /// A per-user directory named by `/bin/bash`'s content, so an OS update starts a new pool.
    fn pool_dir() -> Result<PathBuf> {
        let digest = Sha256::digest(fs::read(BASH).context("read /bin/bash")?);
        let name: String = digest[..4]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // macOS gives each user a private temporary directory. The short name keeps a
        // control socket in a launch directory under the 104-byte socket path limit.
        let pool = std::env::temp_dir().join(format!("gobby-sb-{name}"));
        fs::create_dir_all(&pool).context("create signed bash pool")?;
        Ok(pool)
    }

    /// Pool entry `index`, built from `source` on first use by any process.
    fn entry(pool: &Path, index: usize, source: &Path) -> Result<PathBuf> {
        let entry = pool.join(format!("bash-{index}"));
        if entry.is_file() {
            return Ok(entry);
        }
        let _build = BUILD.lock().unwrap_or_else(PoisonError::into_inner);
        if entry.is_file() {
            return Ok(entry);
        }
        let staged = pool.join(format!(".bash-{index}.{}", std::process::id()));
        let _ = fs::remove_file(&staged);
        fs::copy(source, &staged).context("stage bash fixture")?;
        if index == 0 {
            sign(&staged)?;
        }
        // Publish without replacing: a racing process may have published this entry
        // first, and its inode may already be running.
        let published = match fs::hard_link(&staged, &entry) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        };
        let _ = fs::remove_file(&staged);
        published.context("publish bash fixture")?;
        Ok(entry)
    }

    /// Signs ad hoc under one fixed identifier, so every entry carries identical bytes.
    fn sign(binary: &Path) -> Result<()> {
        let status = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "gobby-fixture-bash",
            ])
            .arg(binary)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("run codesign for bash fixture")?;
        ensure!(status.success(), "codesign bash fixture: {status}");
        Ok(())
    }
}
