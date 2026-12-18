//! Launchable copies of `/bin/bash` for process-identity fixtures.
//!
//! macOS kills an Apple binary run outside its trusted location, so a copy must be
//! re-signed ad hoc before it can be launched. Signing a fresh copy for every test, then
//! deleting it with the test's directory, hands syspolicyd files that change or vanish
//! while their assessment is queued, and repeated bursts of that crash syspolicyd. Here
//! each copy is signed once per machine and `/bin/bash` version, kept in a per-user,
//! content-addressed pool, and never rewritten or deleted. Tests hard-link a pool entry
//! to the name they need, so renames and unlinks touch links only.

use std::path::Path;

use anyhow::{Context, Result};

const BASH: &str = "/bin/bash";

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
    use std::sync::{Mutex, PoisonError};

    use anyhow::{Context, Result, ensure};
    use sha2::{Digest, Sha256};

    use super::BASH;

    /// The next entry this process hands out, so each call gets its own inode.
    static NEXT_ENTRY: AtomicUsize = AtomicUsize::new(0);
    /// Serializes this process's cold-pool builds.
    static BUILD: Mutex<()> = Mutex::new(());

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
        let name: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // macOS gives each user a private temporary directory.
        let pool = std::env::temp_dir().join(format!("gobby-signed-bash-{name}"));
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
