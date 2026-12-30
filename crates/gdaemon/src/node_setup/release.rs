//! Offline verification of an extracted node release bundle.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_core::config::{NODE_RELEASE_MANIFEST_MAX_BYTES_KEY, exact_key_default};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

mod archive;
pub use archive::{BundleStageError, SignedArchive};

#[cfg(test)]
mod tests;

const PUBLIC_KEY: &str = include_str!("../../assets/release-signing.pub");
const PUBLIC_KEY_START: &str = "-----BEGIN PUBLIC KEY-----";
const PUBLIC_KEY_END: &str = "-----END PUBLIC KEY-----";
// DER SubjectPublicKeyInfo for Ed25519 with a 32-byte public key.
const ED25519_SPKI_PREFIX: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
const MANIFEST_NAME: &str = "node-release.json";
const SIGNATURE_NAME: &str = "node-release.json.sig";
const SIGNATURE_BYTES: u64 = 64;

pub use gobby_core::installed_set::promotion::bundle::NODE_BUNDLE_MEMBERS as BUNDLE_MEMBERS;

/// Metadata signed by the node release publisher.
#[derive(Debug, Deserialize)]
pub struct NodeRelease {
    pub release: String,
    pub contract: u64,
    pub versions: BTreeMap<String, String>,
    pub members: BTreeMap<String, BTreeMap<String, String>>,
}

/// A snapshot of the signed metadata after checking the bundle's files.
/// Promotion must check the bytes in its own staging directory before use.
#[derive(Debug)]
pub struct VerifiedBundle {
    manifest: NodeRelease,
    manifest_bytes: Vec<u8>,
}

impl VerifiedBundle {
    pub fn manifest(&self) -> &NodeRelease {
        &self.manifest
    }

    /// Original signed bytes, suitable for writing the installed release receipt.
    pub fn manifest_bytes(&self) -> &[u8] {
        &self.manifest_bytes
    }
}

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("invalid Ed25519 release public key")]
    PublicKey,
    #[error("node release signature did not verify")]
    Signature,
    #[error("invalid node release manifest: {0}")]
    Manifest(#[from] serde_json::Error),
    #[error("node release manifest exceeds the configured limit of {limit} bytes")]
    ManifestTooLarge { limit: u64 },
    #[error("node release manifest has no members for {target}")]
    MissingTarget { target: String },
    #[error("node release manifest has no {field} for {member}")]
    MissingMember {
        member: &'static str,
        field: &'static str,
    },
    #[error("node release manifest contains unexpected members in {field}")]
    UnexpectedMember { field: &'static str },
    #[error("node release member {member} failed SHA-256 verification")]
    MemberDigest { member: &'static str },
    #[error("could not read node release file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Verifies detached Ed25519 release signatures with the release trust root.
pub struct ReleaseVerifier {
    key: [u8; 32],
    manifest_max_bytes: u64,
}

impl ReleaseVerifier {
    pub fn embedded() -> Result<Self, ReleaseError> {
        Self::from_pem(PUBLIC_KEY)
    }

    /// Use the node release manifest limit from an effective runtime configuration snapshot.
    pub fn with_manifest_config(mut self, configured: Option<&serde_json::Value>) -> Self {
        if let Some(limit) = configured
            .and_then(serde_json::Value::as_u64)
            .filter(|limit| *limit > 0)
        {
            self.manifest_max_bytes = limit;
        }
        self
    }

    fn from_pem(pem: &str) -> Result<Self, ReleaseError> {
        let body = pem
            .trim()
            .strip_prefix(PUBLIC_KEY_START)
            .and_then(|body| body.strip_suffix(PUBLIC_KEY_END))
            .ok_or(ReleaseError::PublicKey)?;
        let encoded: String = body.split_ascii_whitespace().collect();
        let der = STANDARD
            .decode(encoded)
            .map_err(|_| ReleaseError::PublicKey)?;
        let key = der
            .strip_prefix(ED25519_SPKI_PREFIX)
            .and_then(|key| key.try_into().ok())
            .ok_or(ReleaseError::PublicKey)?;
        let manifest_max_bytes = exact_key_default(NODE_RELEASE_MANIFEST_MAX_BYTES_KEY)
            .and_then(serde_json::Value::as_u64)
            .expect("the node manifest limit has a registered unsigned default");
        Ok(Self {
            key,
            manifest_max_bytes,
        })
    }

    pub fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), ReleaseError> {
        UnparsedPublicKey::new(&ED25519, &self.key)
            .verify(message, signature)
            .map_err(|_| ReleaseError::Signature)
    }

    /// Authenticate the manifest bytes before deserializing release metadata.
    pub fn verify_manifest(
        &self,
        manifest: &[u8],
        signature: &[u8],
    ) -> Result<NodeRelease, ReleaseError> {
        self.check_manifest_size(manifest.len())?;
        self.verify_signature(manifest, signature)?;
        Ok(serde_json::from_slice(manifest)?)
    }

    /// Check the manifest and all six binaries in an extracted bundle directory.
    pub fn verify_bundle_dir(
        &self,
        directory: &Path,
        target: &str,
    ) -> Result<VerifiedBundle, ReleaseError> {
        let manifest_bytes = read_file(
            &directory.join(MANIFEST_NAME),
            self.manifest_max_bytes.saturating_add(1),
        )?;
        self.check_manifest_size(manifest_bytes.len())?;
        let signature = read_file(&directory.join(SIGNATURE_NAME), SIGNATURE_BYTES + 1)?;
        let manifest = self.verify_manifest(&manifest_bytes, &signature)?;
        let digests = manifest
            .members
            .get(target)
            .ok_or_else(|| ReleaseError::MissingTarget {
                target: target.to_owned(),
            })?;
        check_members(&manifest.versions, "versions")?;
        check_members(digests, "SHA-256 digests")?;
        for member in BUNDLE_MEMBERS {
            let path = directory.join(member);
            if file_sha256(&path).map_err(|source| read_error(&path, source))? != digests[member] {
                return Err(ReleaseError::MemberDigest { member });
            }
        }
        Ok(VerifiedBundle {
            manifest,
            manifest_bytes,
        })
    }

    pub(super) fn read_installed_manifest(&self, path: &Path) -> Result<NodeRelease, ReleaseError> {
        let manifest = read_file(path, self.manifest_max_bytes.saturating_add(1))?;
        self.check_manifest_size(manifest.len())?;
        let manifest: NodeRelease = serde_json::from_slice(&manifest)?;
        check_members(&manifest.versions, "versions")?;
        Ok(manifest)
    }

    fn check_manifest_size(&self, length: usize) -> Result<(), ReleaseError> {
        if length as u64 > self.manifest_max_bytes {
            return Err(ReleaseError::ManifestTooLarge {
                limit: self.manifest_max_bytes,
            });
        }
        Ok(())
    }
}

/// The release asset's target label on this machine.
pub fn bundle_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("Darwin-arm64"),
        ("macos", "x86_64") => Some("Darwin-x86_64"),
        ("linux", "x86_64") => Some("Linux-x86_64"),
        ("linux", "aarch64") => Some("Linux-aarch64"),
        _ => None,
    }
}

fn check_members(
    members: &BTreeMap<String, String>,
    field: &'static str,
) -> Result<(), ReleaseError> {
    for member in BUNDLE_MEMBERS {
        if !members.contains_key(member) {
            return Err(ReleaseError::MissingMember { member, field });
        }
    }
    if members.len() != BUNDLE_MEMBERS.len() {
        return Err(ReleaseError::UnexpectedMember { field });
    }
    Ok(())
}

fn file_sha256(path: &Path) -> io::Result<String> {
    let mut file = open_regular(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(&buffer[..bytes_read]);
    }
}

fn read_file(path: &Path, length: u64) -> Result<Vec<u8>, ReleaseError> {
    let file = open_regular(path).map_err(|source| read_error(path, source))?;
    let mut bytes = Vec::new();
    file.take(length)
        .read_to_end(&mut bytes)
        .map_err(|source| read_error(path, source))?;
    Ok(bytes)
}

fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    Ok(file)
}

fn read_error(path: &Path, source: io::Error) -> ReleaseError {
    ReleaseError::Read {
        path: path.to_owned(),
        source,
    }
}
