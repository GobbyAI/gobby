//! The lock around every change of the managed services.
//!
//! The file and its lock are Python's, so a Python command and this code exclude each other.
//! The holder's description is for people only; the operating system's lock decides.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, Write as _};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_core::child::CancelSignal;
use gobby_core::durable_file::try_exclusive_lock;

const POLL: Duration = Duration::from_millis(50);
/// More than any description that a holder writes.
const MAX_HOLDER: u64 = 512;

/// The held lock. Dropping it, or the end of the process, releases it.
pub struct ServicesLock(File);

impl Drop for ServicesLock {
    fn drop(&mut self) {
        // Closing the file releases the lock, so a description that stays only names a past
        // holder.
        let _ = self.0.set_len(0);
    }
}

/// Waits up to `timeout` for the lock of `home`, then names its holder.
pub async fn acquire(
    home: &Path,
    operation: &str,
    timeout: Duration,
    cancel: &CancelSignal,
) -> Result<ServicesLock, String> {
    let path = home.join("managed-services.lock");
    let failed =
        |error: std::io::Error| format!("Could not take the managed-services lock: {error}");
    let mut file = open(home, &path).map_err(failed)?;
    let deadline = Instant::now() + timeout;
    loop {
        match try_exclusive_lock(&file) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(failed(error)),
        }
        if cancel.is_cancelled() {
            return Err("Interrupted while waiting for the managed-services lock".into());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out after {}s waiting for managed-services lock; holder: {}",
                timeout.as_secs_f64(),
                holder(&file)
            ));
        }
        tokio::time::sleep(POLL).await;
    }
    describe(&mut file, operation).map_err(failed)?;
    Ok(ServicesLock(file))
}

fn open(home: &Path, path: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(home)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.mode(0o600).custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "the lock must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.nlink() != 1 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "the lock must have one link",
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "the lock must not be a reparse point",
            ));
        }
    }
    Ok(file)
}

fn describe(file: &mut File, operation: &str) -> std::io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let text = format!(
        "{{\"acquired_at\": {now}, \"operation\": \"{operation}\", \"pid\": {}, \
         \"thread\": \"MainThread\"}}",
        std::process::id()
    );
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn holder(file: &File) -> String {
    let mut bytes = Vec::new();
    let read = file.take(MAX_HOLDER).read_to_end(&mut bytes);
    if let Err(error) = read {
        return format!("unreadable ({error})");
    }
    let text = super::compose::printable(&String::from_utf8_lossy(&bytes));
    if text.is_empty() {
        "unknown".into()
    } else {
        text
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    #[test]
    fn a_link_cannot_be_used_as_the_lock() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        std::fs::create_dir(&home)?;
        let outside = root.path().join("outside");
        std::fs::write(&outside, "unchanged")?;
        let link = home.join("managed-services.lock");
        symlink(&outside, &link)?;

        assert!(super::open(&home, &link).is_err());
        assert_eq!(std::fs::read_to_string(&outside)?, "unchanged");
        Ok(())
    }
}
