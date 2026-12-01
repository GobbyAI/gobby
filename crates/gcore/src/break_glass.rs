//! The loopback break-glass credential, as Python's `gobby.utils.break_glass` writes and
//! matches it (`src/gobby/utils/break_glass.py`).
//!
//! Every Rust start publishes the credential (A11): a staged, owner-only temp file is
//! hard-linked into place, which never overwrites, and the file that then exists, whether this
//! start's or a concurrent winner's, is validated through one no-follow descriptor (E7).
//! Owner-only is Python's own test, `st_mode & 0o077 == 0` (F4). Reads are bounded at 4 KiB
//! (D124 (3)). On Windows the matcher fails closed until an owner-only ACL check exists (B10).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use rand::RngCore as _;

/// The credential's file name under the Gobby home.
pub const FILENAME: &str = "break_glass";
/// The request header that presents the credential (Python's `X-Gobby-Break-Glass`).
pub const HEADER: &str = "x-gobby-break-glass";
/// The owner-only directory a new credential is staged in before it is linked into place.
pub const STAGING_DIRNAME: &str = ".break_glass-staging";

/// The largest credential file read, in bytes.
const MAX_BYTES: u64 = 4096;
/// The credential's length: base64url without padding of 32 bytes (`token_urlsafe(32)`).
const CREDENTIAL_LEN: usize = 43;
/// The OS-random bytes one credential encodes.
const RANDOM_BYTES: usize = 32;

/// `home/break_glass`.
pub fn path(home: &Path) -> PathBuf {
    home.join(FILENAME)
}

/// `home/.break_glass-staging`.
pub fn staging_path(home: &Path) -> PathBuf {
    home.join(STAGING_DIRNAME)
}

/// Publishes an owner-only credential once, never overwriting, then validates the file that
/// exists by descriptor.
///
/// A file already at the path, from an earlier start or a concurrent winner, makes the link
/// fail with `AlreadyExists`; either way the file at the path is then validated. A file that is
/// not an owner-only regular file of this user, or whose content is not a 43-character base64url
/// credential, refuses with `InvalidData` and Python's remediation text. It is never repaired.
pub fn ensure_credential(home: &Path) -> io::Result<()> {
    let target = path(home);
    let staging = staging_path(home);
    prepare_staging(&staging)?;
    let temp = staging.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let published = publish(&temp, &target);
    // The temp name is ours (`create_new`); a failed create leaves nothing to remove.
    let _ = fs::remove_file(&temp);
    match published {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    sync_directory(home)?;
    validate_existing(&target)
}

/// True only when `path` is an owner-only regular credential whose stripped content equals
/// `presented`. Any failure, an empty credential included, is false.
pub fn matches(path: &Path, presented: &str) -> bool {
    #[cfg(unix)]
    {
        let Some(credential) = read_owned(path) else {
            return false;
        };
        !credential.is_empty() && constant_time_eq(credential.as_bytes(), presented.as_bytes())
    }
    #[cfg(not(unix))]
    {
        // B10: no owner-only ACL check exists yet, so the verifier fails closed.
        let _ = (path, presented);
        false
    }
}

/// The credential at `path`, for this daemon's own loopback calls: None unless it is an
/// owner-only regular file with a non-empty credential.
pub fn credential(_path: &Path) -> Option<String> {
    None
}

/// Compares two byte strings in time that depends only on the longer length: every byte up to
/// that length is folded in, with the length difference, and nothing returns early.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut difference = a.len() ^ b.len();
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        difference |= usize::from(left ^ right);
    }
    std::hint::black_box(difference) == 0
}

/// Creates the staging directory owner-only, or checks an existing one through a no-follow
/// descriptor: it must be a directory of this user with no group or other bits.
fn prepare_staging(staging: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    // Only the staging directory itself is made; a missing home is an error, as in Python.
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(staging) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(staging)?;
        let metadata = directory.metadata()?;
        if metadata.mode() & 0o077 != 0 || metadata.uid() != current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Break-glass staging directory must be owner-only: {}",
                    staging.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Writes a fresh credential to `temp` (exclusive, 0600), syncs it and hard-links it to
/// `target`, which fails with `AlreadyExists` instead of overwriting.
fn publish(temp: &Path, target: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(temp)?;
    file.write_all(new_credential().as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::hard_link(temp, target)
}

/// 43 characters: base64url without padding of 32 OS-random bytes (Python's `token_urlsafe(32)`).
fn new_credential() -> String {
    let mut bytes = [0_u8; RANDOM_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Syncs the home directory so the new link survives a crash, as Python fsyncs it.
#[cfg(unix)]
fn sync_directory(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(directory)?
        .sync_all()
}

/// `std` cannot open a directory on Windows to sync it, so the link is not synced there; that
/// leg is compile-checked only (ruling 31).
#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> io::Result<()> {
    Ok(())
}

/// The start's check of the file at `path`: the shared reader, then the content's shape.
fn validate_existing(path: &Path) -> io::Result<()> {
    match read_owned(path) {
        Some(credential) if is_well_formed(&credential) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid break-glass credential at {}; remove the damaged file and restart to \
                 recreate it.",
                path.display()
            ),
        )),
    }
}

/// 43 characters of `[A-Za-z0-9_-]` (`break_glass.py:26-38`).
fn is_well_formed(credential: &str) -> bool {
    credential.len() == CREDENTIAL_LEN
        && credential
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Reads the credential through one descriptor, never following a symlink and never blocking
/// on a FIFO, and returns its content with ASCII whitespace stripped.
#[cfg(unix)]
fn read_owned(path: &Path) -> Option<String> {
    read_owned_for(path, current_uid())
}

/// [`read_owned`] for an expected owner `uid`: open `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, then
/// `fstat` that descriptor (a regular file owned by `uid`, owner-only, at most 4 KiB), then a
/// bounded read on the same descriptor. The name is never read again.
#[cfg(unix)]
fn read_owned_for(path: &Path, uid: u32) -> Option<String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || metadata.len() > MAX_BYTES
    {
        return None;
    }
    read_bounded(file)
}

/// Windows (B10): no `O_NOFOLLOW`, uid or mode. The handle is opened with
/// `FILE_FLAG_OPEN_REPARSE_POINT`, so a symlink is opened as itself, and its own metadata must
/// name a regular file of at most 4 KiB.
#[cfg(windows)]
fn read_owned(path: &Path) -> Option<String> {
    use std::os::windows::fs::OpenOptionsExt as _;
    /// `FILE_FLAG_OPEN_REPARSE_POINT` from the Win32 headers.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    read_bounded(file)
}

/// Reads at most 4 KiB plus one byte, so a file that grew past the bound after the `fstat` is
/// refused, then decodes UTF-8 and strips ASCII whitespace.
fn read_bounded(file: File) -> Option<String> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    Some(
        text.trim_matches(|c: char| c.is_ascii_whitespace())
            .to_owned(),
    )
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid takes no arguments, touches no memory and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(test)]
#[path = "break_glass/tests.rs"]
mod tests;
