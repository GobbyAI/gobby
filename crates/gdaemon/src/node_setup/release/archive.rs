use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use gobby_core::tar::{TarCompletion, TarError, read_gzip_tar};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::VerifiedBundle;
use super::{BUNDLE_MEMBERS, MANIFEST_NAME, ReleaseError, ReleaseVerifier, SIGNATURE_NAME};

const BUNDLE_DIRECTORY: &str = "gobby-node";

/// Downloaded release data and the caller's configured decompression budget.
pub struct SignedArchive<'a> {
    pub bytes: &'a [u8],
    pub checksums: &'a [u8],
    pub signature: &'a [u8],
    pub decoded_limit: u64,
}

#[derive(Debug, Error)]
pub enum BundleStageError {
    #[error(transparent)]
    Release(#[from] ReleaseError),
    #[error("invalid SHA256SUMS at line {line}")]
    Checksums { line: usize },
    #[error("SHA256SUMS repeats asset {asset}")]
    DuplicateAsset { asset: String },
    #[error("SHA256SUMS has no entry for {asset}")]
    MissingAsset { asset: String },
    #[error("node release archive failed SHA-256 verification")]
    ArchiveDigest,
    #[error("node release archive contains an unexpected entry: {name:?}")]
    ArchiveEntry { name: String },
    #[error(transparent)]
    Tar(#[from] TarError),
    #[error("node release archive contains release {actual:?}, expected {expected}")]
    ReleaseVersion { actual: String, expected: String },
    #[error("could not stage node release archive: {0}")]
    Stage(#[from] io::Error),
}

impl ReleaseVerifier {
    /// Verify compressed bytes before extraction, and the manifest and executables
    /// before making the staged directory visible at its final destination.
    pub fn stage_archive(
        &self,
        archive: SignedArchive<'_>,
        target: &str,
        release: &str,
        destination: &Path,
    ) -> Result<VerifiedBundle, BundleStageError> {
        self.verify_signature(archive.checksums, archive.signature)?;
        let sums = parse_checksums(archive.checksums)?;
        let asset = format!("gobby-node-{target}.tar.gz");
        let expected = sums
            .get(asset.as_str())
            .ok_or_else(|| BundleStageError::MissingAsset {
                asset: asset.clone(),
            })?;
        let archive_digest = format!("{:x}", Sha256::digest(archive.bytes));
        if !expected.eq_ignore_ascii_case(&archive_digest) {
            return Err(BundleStageError::ArchiveDigest);
        }

        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let temporary = tempfile::Builder::new()
            .prefix(".node-bundle-")
            .tempdir_in(parent)?;
        let extracted = temporary.path().join(BUNDLE_DIRECTORY);
        fs::create_dir(&extracted)?;
        extract_archive(archive, &extracted)?;
        let verified = self.verify_bundle_dir(&extracted, target)?;
        if verified.manifest().release != release {
            return Err(BundleStageError::ReleaseVersion {
                actual: verified.manifest().release.clone(),
                expected: release.to_owned(),
            });
        }
        fs::rename(extracted, destination)?;
        Ok(verified)
    }
}

fn parse_checksums(bytes: &[u8]) -> Result<BTreeMap<&str, &str>, BundleStageError> {
    let mut sums = BTreeMap::new();
    let rows = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    for (index, row) in rows.split(|byte| *byte == b'\n').enumerate() {
        let invalid = || BundleStageError::Checksums { line: index + 1 };
        let row = std::str::from_utf8(row).map_err(|_| invalid())?;
        let (digest, filename) = row.split_once(' ').ok_or_else(invalid)?;
        let filename = filename
            .strip_prefix(' ')
            .or_else(|| filename.strip_prefix('*'))
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
            .ok_or_else(invalid)?;
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        if sums.insert(filename, digest).is_some() {
            return Err(BundleStageError::DuplicateAsset {
                asset: filename.to_owned(),
            });
        }
    }
    Ok(sums)
}

fn extract_archive(archive: SignedArchive<'_>, directory: &Path) -> Result<(), BundleStageError> {
    read_gzip_tar(
        archive.bytes,
        TarCompletion::Bounded {
            decoded_limit: archive.decoded_limit,
        },
        |member, body| {
            if member.kind == b'5'
                && member.name.trim_end_matches('/') == BUNDLE_DIRECTORY
                && member.size == 0
            {
                return Ok(());
            }
            let filename = member.name.strip_prefix("gobby-node/");
            if matches!(member.kind, b'0' | b'\0')
                && let Some(filename) = filename
            {
                let executable = BUNDLE_MEMBERS.contains(&filename);
                if executable || matches!(filename, MANIFEST_NAME | SIGNATURE_NAME) {
                    write_entry(&directory.join(filename), body, executable)?;
                    return Ok(());
                }
            }
            Err(BundleStageError::ArchiveEntry { name: member.name })
        },
    )
}

fn write_entry(path: &Path, body: &mut dyn Read, executable: bool) -> io::Result<()> {
    let mut file = File::options().write(true).create_new(true).open(path)?;
    io::copy(body, &mut file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = if executable { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    file.sync_all()
}
