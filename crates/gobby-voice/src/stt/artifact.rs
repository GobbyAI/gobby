//! Pinned artifact identities for the local Whisper engine.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use gobby_core::files_home::FilesHomeError;
use gobby_core::files_home::held_folder::HeldFolder;
use reqwest::StatusCode;
use reqwest::header::{AsHeaderName, HeaderMap, LOCATION};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

// Voice plan §7 pins the byte host returned by the upstream no-follow lookup.
pub(super) const ARTIFACT_BYTE_HOST: &str = "us.aws.cdn.hf.co";

/// Compare a reader's complete contents with a pinned lowercase SHA-256 digest.
pub fn verify_sha256(mut reader: impl Read, expected_sha256: &str) -> io::Result<bool> {
    let mut hasher = Sha256::new();
    io::copy(&mut reader, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()) == expected_sha256)
}

/// Verify an installed artifact and return the same open file at its start.
pub fn verify_installed_artifact(mut file: File, expected_sha256: &str) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "installed Whisper artifact must be a regular file",
        ));
    }
    file.rewind()?;
    if !verify_sha256(&mut file, expected_sha256)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Whisper artifact digest mismatch",
        ));
    }
    file.rewind()?;
    Ok(file)
}

/// Hold an existing private cache directory for confined artifact opens on Unix.
///
/// Other platforms return [`io::ErrorKind::Unsupported`] before accessing `path`.
pub fn hold_artifact_cache(path: &Path) -> io::Result<HeldFolder> {
    HeldFolder::hold_private(path).map_err(cache_folder_error)
}

pub(super) fn cache_folder_error(error: FilesHomeError) -> io::Error {
    match error {
        FilesHomeError::Untrusted(_) => io::Error::new(io::ErrorKind::PermissionDenied, error),
        FilesHomeError::Io(error) => error,
        FilesHomeError::Unsupported => io::Error::new(io::ErrorKind::Unsupported, error),
        error => io::Error::other(error),
    }
}

#[cfg(unix)]
pub(crate) fn open_model_cache(path: &Path, leaf: &str, create: bool) -> io::Result<HeldFolder> {
    let Some(home) = path
        .parent()
        .filter(|parent| parent.ends_with("models") && path.ends_with(leaf))
        .and_then(Path::parent)
    else {
        return hold_artifact_cache(path);
    };
    let home = hold_artifact_cache(home)?;
    let models = open_cache_child(&home, "models", HeldFolder::owned_folder, create)?;
    open_cache_child(&models, leaf, HeldFolder::private_folder, create)
}

#[cfg(unix)]
pub(crate) fn open_cache_child(
    parent: &HeldFolder,
    name: &str,
    open: fn(&HeldFolder, &OsStr) -> Result<HeldFolder, FilesHomeError>,
    create: bool,
) -> io::Result<HeldFolder> {
    let name = OsStr::new(name);
    match open(parent, name) {
        Err(FilesHomeError::Io(error)) if create && error.kind() == io::ErrorKind::NotFound => {
            match parent.create_private_folder(name) {
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                    open(parent, name)
                }
                result => result,
            }
        }
        result => result,
    }
    .map_err(cache_folder_error)
}

/// Open a regular artifact entry below a held, trusted cache directory.
///
/// Supply a cache directory whose ownership and permissions are already trusted.
/// The name must be a single entry. Links and non-regular entries are refused.
pub fn open_cache_artifact(cache: &HeldFolder, filename: &str) -> io::Result<File> {
    cache
        .open(OsStr::new(filename))
        .map_err(cache_artifact_error)
}

/// Open an artifact from an owner-only cache with explicit file ownership checks.
pub fn open_owned_cache_artifact(cache: &HeldFolder, filename: &str) -> io::Result<File> {
    #[cfg(unix)]
    {
        cache
            .open_owned(OsStr::new(filename))
            .map_err(cache_artifact_error)
    }
    #[cfg(not(unix))]
    {
        let _ = (cache, filename);
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn cache_artifact_error(error: FilesHomeError) -> io::Error {
    match error {
        FilesHomeError::InvalidPath
        | FilesHomeError::Symlink
        | FilesHomeError::NotRegular
        | FilesHomeError::HardLinked => io::Error::new(io::ErrorKind::InvalidInput, error),
        error => cache_folder_error(error),
    }
}

/// Open and verify a pinned artifact through the supplied cache opener.
///
/// The opener receives only the pinned filename and must confine the open to the
/// trusted cache, for example with [`open_cache_artifact`]. Unknown model names
/// return `Ok(None)` without calling it.
/// Open and verification errors propagate. A verified file is returned rewound.
pub fn resolve_installed_artifact(
    request: ArtifactRequest<'_>,
    open: impl FnOnce(&str) -> io::Result<File>,
) -> io::Result<Option<File>> {
    let Some(artifact) = lookup(request) else {
        return Ok(None);
    };
    let file = open(artifact.filename)?;
    verify_installed_artifact(file, artifact.sha256).map(Some)
}

/// Verify and atomically publish bytes in a trusted destination directory.
pub fn publish_artifact(
    mut reader: impl Read,
    destination: &Path,
    expected_sha256: &str,
) -> io::Result<()> {
    let directory = destination.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let mut temporary = NamedTempFile::new_in(directory)?;
    let file = temporary.as_file_mut();
    io::copy(&mut reader, file)?;
    file.flush()?;
    file.rewind()?;
    if !verify_sha256(&mut *file, expected_sha256)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Whisper artifact digest mismatch",
        ));
    }
    file.sync_all()?;
    temporary
        .persist(destination)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Verify and publish a complete artifact byte response.
///
/// Pass the response from the admitted byte locator with redirects disabled.
/// Only HTTP 200 proceeds to the body and trusted cache destination.
pub fn publish_byte_response(
    status: StatusCode,
    body: impl Read,
    destination: &Path,
    expected_sha256: &str,
) -> io::Result<()> {
    if status != StatusCode::OK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Whisper byte response must be HTTP 200",
        ));
    }
    publish_artifact(body, destination, expected_sha256)
}

/// Admit an absolute byte locator on the approved HTTPS host without making a request.
pub fn admit_byte_locator(locator: &str) -> Option<reqwest::Url> {
    let (scheme, remainder) = locator.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }

    // Check the raw authority before URL parsing can discard empty userinfo.
    let authority = remainder.split(['/', '?', '#']).next()?;
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    if !host.eq_ignore_ascii_case(ARTIFACT_BYTE_HOST) {
        return None;
    }

    reqwest::Url::parse(locator).ok()
}

/// The Whisper artifact to resolve.
#[derive(Clone, Copy)]
pub enum ArtifactRequest<'a> {
    /// Resolve an exact model name from `voice.whisper_model_size`.
    Model(&'a str),
    /// Resolve the fixed voice activity detection model.
    Vad,
}

/// Resolve the pinned HTTPS metadata URL without making a request.
///
/// The URL components come from the artifact table. Unknown model names return `None`.
pub fn metadata_url(request: ArtifactRequest<'_>) -> Option<reqwest::Url> {
    let artifact = lookup(request)?;
    reqwest::Url::parse(&format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        artifact.repository, artifact.revision, artifact.filename
    ))
    .ok()
}

/// Validate a pinned metadata redirect before admitting its byte locator.
///
/// Pass the response from the pinned HTTPS metadata URL with redirects disabled.
/// Keep the returned locator's signed query out of logs.
pub fn admit_metadata_redirect(
    request: ArtifactRequest<'_>,
    status: StatusCode,
    headers: &HeaderMap,
) -> Option<reqwest::Url> {
    if status != StatusCode::FOUND {
        return None;
    }

    let artifact = lookup(request)?;
    let revision = single_header(headers, "x-repo-commit")?;
    let digest = single_header(headers, "x-linked-etag")?
        .strip_prefix('"')?
        .strip_suffix('"')?;
    if revision != artifact.revision || digest != artifact.sha256 {
        return None;
    }

    admit_byte_locator(single_header(headers, LOCATION)?)
}

fn single_header(headers: &HeaderMap, name: impl AsHeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).into_iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

/// Immutable upstream identity of a Whisper artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedArtifact {
    /// Upstream repository on the approved model host.
    pub repository: &'static str,
    /// Exact upstream revision.
    pub revision: &'static str,
    /// Exact upstream and cache filename.
    pub filename: &'static str,
    /// Lowercase hexadecimal SHA-256 of the artifact bytes.
    pub sha256: &'static str,
}

/// Resolve an approved identity without accessing the network or filesystem.
pub fn lookup(request: ArtifactRequest<'_>) -> Option<PinnedArtifact> {
    let ArtifactRequest::Model(name) = request else {
        return Some(PinnedArtifact {
            repository: "ggml-org/whisper-vad",
            revision: "e5614ed76a5dd4b03fad5068c89efcd2617a9d1e",
            filename: "ggml-silero-v5.1.2.bin",
            sha256: "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf",
        });
    };

    let (filename, sha256) = match name {
        "tiny" => (
            "ggml-tiny.bin",
            "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        ),
        "base" => (
            "ggml-base.bin",
            "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        ),
        "small" => (
            "ggml-small.bin",
            "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        ),
        "medium" => (
            "ggml-medium.bin",
            "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208",
        ),
        "tiny.en" => (
            "ggml-tiny.en.bin",
            "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
        ),
        "base.en" => (
            "ggml-base.en.bin",
            "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
        ),
        "small.en" => (
            "ggml-small.en.bin",
            "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
        ),
        "medium.en" => (
            "ggml-medium.en.bin",
            "cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356",
        ),
        "large-v1" => (
            "ggml-large-v1.bin",
            "7d99f41a10525d0206bddadd86760181fa920438b6b33237e3118ff6c83bb53d",
        ),
        "large-v2" => (
            "ggml-large-v2.bin",
            "9a423fe4d40c82774b6af34115b8b935f34152246eb19e80e376071d3f999487",
        ),
        "large-v3" | "large" => (
            "ggml-large-v3.bin",
            "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
        ),
        "large-v3-turbo" | "turbo" => (
            "ggml-large-v3-turbo.bin",
            "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        ),
        _ => return None,
    };

    Some(PinnedArtifact {
        repository: "ggerganov/whisper.cpp",
        revision: "fb5ed9369c26eaf08392504d8446da431e0fffb9",
        filename,
        sha256,
    })
}
