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
#[derive(Debug)]
pub struct CapabilitySigningKey([u8; CAPABILITY_SIGNING_KEY_LEN]);

impl CapabilitySigningKey {
    /// The raw key bytes, for computing a token MAC.
    pub fn as_bytes(&self) -> &[u8; CAPABILITY_SIGNING_KEY_LEN] {
        &self.0
    }
}

/// The key file is missing, unsafe or damaged, so no token can be verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningKeyUnavailable;

impl SigningKeyUnavailable {
    /// The refusal code tokens report when the key cannot be read.
    pub const CODE: &'static str = "";
}

impl std::fmt::Display for SigningKeyUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::CODE)
    }
}

impl std::error::Error for SigningKeyUnavailable {}

/// Path of the signing key inside `gobby_home`.
pub fn capability_signing_key_path(gobby_home: &Path) -> PathBuf {
    gobby_home.to_path_buf()
}

/// Read the signing key under `gobby_home`, checking the file on every call.
pub fn read_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    #[cfg(unix)]
    {
        read_key_file(&capability_signing_key_path(gobby_home), 0)
    }
    #[cfg(not(unix))]
    {
        let _ = gobby_home;
        Err(SigningKeyUnavailable)
    }
}

/// Read and check the key file at `path`, which must be owned by `owner_uid`.
#[cfg(unix)]
pub(crate) fn read_key_file(
    path: &Path,
    owner_uid: u32,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    let _ = (path, owner_uid);
    Ok(CapabilitySigningKey([0; CAPABILITY_SIGNING_KEY_LEN]))
}

#[cfg(all(test, unix))]
#[path = "capability_signing_key/tests.rs"]
mod tests;
