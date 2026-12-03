//! Reader for the daemon's capability signing key.
//!
//! Agent capability tokens are signed with the 32-byte key at
//! `<gobby home>/capability_signing_key`. This module only reads that file; it
//! never creates or rotates it. The reader opens the leaf without following a
//! symlink and accepts only a regular file owned by the process uid, with no
//! group or other mode bits, holding exactly 32 bytes. Every call reads the file
//! again, so a rotated or removed key takes effect on the next verification.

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
pub fn ensure_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    read_capability_signing_key(gobby_home)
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
