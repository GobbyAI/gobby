//! The daemon's capability signing key: its reader and its one-time creation.
//!
//! Agent capability tokens are signed with the 32-byte key at
//! `<gobby home>/capability_signing_key`. The reader never creates that file. It
//! opens the leaf without following a symlink and accepts only a regular file owned
//! by the process uid, with no group or other mode bits, holding exactly 32 bytes.
//! Every call reads the file again, so a rotated or removed key takes effect on the
//! next verification. [`ensure_capability_signing_key`] creates an absent key and
//! never replaces an existing one.

use std::path::{Path, PathBuf};

/// File name of the signing key inside Gobby home.
pub const CAPABILITY_SIGNING_KEY_FILENAME: &str = "capability_signing_key";

/// Exact length of a valid signing key, in bytes.
pub const CAPABILITY_SIGNING_KEY_LEN: usize = 32;

/// A signing key read from a file that passed every check.
///
/// Its `Debug` form is redacted so the key bytes never reach a log.
pub struct CapabilitySigningKey([u8; CAPABILITY_SIGNING_KEY_LEN]);

impl CapabilitySigningKey {
    /// The raw key bytes, for computing a token MAC.
    pub fn as_bytes(&self) -> &[u8; CAPABILITY_SIGNING_KEY_LEN] {
        &self.0
    }
}

impl std::fmt::Debug for CapabilitySigningKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CapabilitySigningKey(..)")
    }
}

/// The key file is missing, unsafe or damaged, so no token can be verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningKeyUnavailable;

impl SigningKeyUnavailable {
    /// The refusal code tokens report when the key cannot be read.
    pub const CODE: &'static str = "signing_key_unavailable";
}

impl std::fmt::Display for SigningKeyUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::CODE)
    }
}

impl std::error::Error for SigningKeyUnavailable {}

/// Path of the signing key inside `gobby_home`.
pub fn capability_signing_key_path(gobby_home: &Path) -> PathBuf {
    gobby_home.join(CAPABILITY_SIGNING_KEY_FILENAME)
}

/// Read the signing key under `gobby_home`, checking the file on every call.
pub fn read_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
        let owner_uid = unsafe { libc::getuid() };
        read_key_file(&capability_signing_key_path(gobby_home), owner_uid)
    }
    #[cfg(not(unix))]
    {
        let _ = gobby_home;
        Err(SigningKeyUnavailable)
    }
}

/// Create the signing key under `gobby_home` when it is absent, then read it.
///
/// Anything already at the key path is left as it is, so an unsafe or damaged key is
/// refused instead of silently rotating live credentials. Concurrent creators all
/// return the one published key. `gobby_home` itself is never created.
pub fn ensure_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    ensure_capability_signing_key_with(gobby_home, || {})
}

/// [`ensure_capability_signing_key`], calling `after_check` once the staging directory is
/// checked and before anything is created in it.
fn ensure_capability_signing_key_with(
    gobby_home: &Path,
    after_check: impl FnOnce(),
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    #[cfg(unix)]
    {
        let path = capability_signing_key_path(gobby_home);
        // A dangling symlink counts as present.
        if std::fs::symlink_metadata(&path).is_err() {
            publish_new_key(gobby_home, &path, after_check).map_err(|_| SigningKeyUnavailable)?;
        }
    }
    #[cfg(not(unix))]
    let _ = after_check;
    read_capability_signing_key(gobby_home)
}

/// Publish a complete random key at `path`, keeping a key that a concurrent creator
/// published first.
///
/// The bytes are staged in the owner-only staging directory, which agent sandboxes
/// deny like the key itself, and hard-linked into place. The key path therefore never
/// holds a partial key, and the link never replaces an existing file.
#[cfg(unix)]
fn publish_new_key(
    gobby_home: &Path,
    path: &Path,
    after_check: impl FnOnce(),
) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let staging = gobby_home.join(format!(".{CAPABILITY_SIGNING_KEY_FILENAME}-staging"));
    ensure_staging_directory(&staging)?;
    after_check();
    let staged = staging.join(format!(
        ".{CAPABILITY_SIGNING_KEY_FILENAME}-{}",
        uuid::Uuid::new_v4()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let published = write_and_link_key(file, &staged, path);
    // The staged name is a second link to the key, so it goes on every outcome.
    let removed = std::fs::remove_file(&staged);
    published?;
    removed?;
    std::fs::File::open(gobby_home)?.sync_all()
}

/// Write random key bytes to the staged `file` and link it to `path`.
#[cfg(unix)]
fn write_and_link_key(mut file: std::fs::File, staged: &Path, path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut bytes = [0_u8; CAPABILITY_SIGNING_KEY_LEN];
    openssl::rand::rand_bytes(&mut bytes)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    match std::fs::hard_link(staged, path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Create or reuse the staging directory; refuse a symlink, a shared mode or another
/// owner.
#[cfg(unix)]
fn ensure_staging_directory(staging: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};

    match std::fs::DirBuilder::new().mode(0o700).create(staging) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let metadata = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(staging)?
        .metadata()?;
    // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
    let owner_uid = unsafe { libc::getuid() };
    if metadata.mode() & 0o077 != 0 || metadata.uid() != owner_uid {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Read and check the key file at `path`, which must be owned by `owner_uid`.
///
/// The leaf is opened `O_NOFOLLOW | O_NONBLOCK`, so a symlink is refused and a FIFO
/// never blocks the open. Every check runs on the opened descriptor, so the bytes
/// returned come from the same inode that was checked.
#[cfg(unix)]
pub(crate) fn read_key_file(
    path: &Path,
    owner_uid: u32,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| SigningKeyUnavailable)?;
    let metadata = file.metadata().map_err(|_| SigningKeyUnavailable)?;
    if !metadata.file_type().is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != owner_uid
    {
        return Err(SigningKeyUnavailable);
    }
    // Reading one byte past the key length tells a long file from an exact one.
    let mut bytes = Vec::with_capacity(CAPABILITY_SIGNING_KEY_LEN + 1);
    file.take(CAPABILITY_SIGNING_KEY_LEN as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SigningKeyUnavailable)?;
    let key: [u8; CAPABILITY_SIGNING_KEY_LEN] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| SigningKeyUnavailable)?;
    Ok(CapabilitySigningKey(key))
}

#[cfg(all(test, unix))]
#[path = "capability_signing_key/tests.rs"]
mod tests;
