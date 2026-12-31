//! Release evidence shared by managed-binary promotion paths.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::durable_file::durable_replace;
use crate::installed_set::native_bin_name;
use crate::version_pins::MANAGED_BIN_VERSION_PINS;

pub mod native;
pub mod workspace;

#[cfg(test)]
mod tests;

/// The receipt records the candidate's bytes before signing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReleaseIdentity {
    pub artifact_sha256: String,
    pub source_identity: String,
    pub version: String,
}

// Same-version admission uses the two authority fields. Historical artifact
// bytes may differ when the source tree is unchanged.
#[derive(Deserialize)]
struct PreviousRelease {
    version: String,
    source_identity: String,
}

/// Verify a candidate's release evidence against the installed binary.
///
/// The promotion caller supplies its bounded version probe and platform-specific
/// legacy comparison on scratch copies. It must check hold and burned-version
/// policy before calling this function, and keep the inputs stable through
/// promotion. Workspace callers supply an independently verified source identity.
pub fn check_binary_release(
    name: &str,
    candidate: &Path,
    bin_dir: &Path,
    workspace: bool,
    source_identity: Option<&str>,
    probe_version: impl Fn(&Path) -> Option<String>,
    same_legacy_executable: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    require_managed_binary(name).map_err(|error| error.to_string())?;
    let version = probe_version(candidate)
        .ok_or_else(|| format!("{name}: candidate did not report a version; rebuild it"))?;
    check_reported_release(
        ReleaseCandidate {
            name,
            candidate,
            bin_dir,
            workspace,
            workspace_root: None,
            source_identity,
        },
        version,
        probe_version,
        same_legacy_executable,
    )
}

struct ReleaseCandidate<'a> {
    name: &'a str,
    candidate: &'a Path,
    bin_dir: &'a Path,
    workspace: bool,
    workspace_root: Option<&'a Path>,
    source_identity: Option<&'a str>,
}

fn check_reported_release(
    candidate: ReleaseCandidate<'_>,
    version: String,
    probe_version: impl Fn(&Path) -> Option<String>,
    same_legacy_executable: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    let ReleaseCandidate {
        name,
        candidate,
        bin_dir,
        workspace,
        workspace_root,
        source_identity,
    } = candidate;
    let workspace = workspace || workspace_root.is_some();
    let source_identity = source_identity.filter(|source| !source.is_empty());
    if workspace && source_identity.is_none() && workspace_root.is_none() {
        return Err(format!(
            "{name}: workspace source identity cannot be verified"
        ));
    }
    let artifact_sha256 = file_digest(candidate)
        .map_err(|error| format!("{name}: cannot hash candidate binary: {error}"))?;
    let computed_source = match (source_identity, workspace_root) {
        (None, Some(root)) => Some(workspace::workspace_source_identity(root, name)?),
        _ => None,
    };
    let source_identity = source_identity.or(computed_source.as_deref());
    let artifact_source = format!("artifact:{artifact_sha256}");
    let identity = ReleaseIdentity {
        version,
        source_identity: source_identity.unwrap_or(&artifact_source).into(),
        artifact_sha256,
    };

    check_installed_release(
        name,
        candidate,
        bin_dir,
        workspace,
        identity,
        probe_version,
        same_legacy_executable,
    )
}

pub(super) fn recheck_component_release(
    name: &str,
    candidate: &Path,
    bin_dir: &Path,
    admitted: ReleaseIdentity,
    probe_version: impl Fn(&Path) -> Option<String>,
) -> Result<ReleaseIdentity, String> {
    let workspace = !admitted.source_identity.starts_with("artifact:");
    check_installed_release(
        name,
        candidate,
        bin_dir,
        workspace,
        admitted,
        probe_version,
        native::same_legacy_executable,
    )
}

fn check_installed_release(
    name: &str,
    candidate: &Path,
    bin_dir: &Path,
    workspace: bool,
    mut identity: ReleaseIdentity,
    probe_version: impl Fn(&Path) -> Option<String>,
    same_legacy_executable: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    let installed = bin_dir.join(native_bin_name(name));
    let installed_version = match installed.metadata() {
        Ok(metadata) if metadata.is_file() => probe_version(&installed),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(identity),
        _ => None,
    }
    .ok_or_else(|| {
        format!(
            "{name}: installed version cannot be verified; remove the unverified installed binary, then rebuild and install"
        )
    })?;
    if installed_version != identity.version {
        return Ok(identity);
    }

    let refusal = || {
        let remedy = if workspace {
            "bump its patch version before promotion"
        } else {
            "the publisher must bump its patch version; install a newer published release"
        };
        format!(
            "{name}: changed or unverified source under installed version {installed_version}; {remedy}"
        )
    };
    let artifact_source = format!("artifact:{}", identity.artifact_sha256);
    let receipt = bin_dir.join(format!(".{name}-release-identity.json"));
    match receipt.try_exists() {
        Ok(true) => {
            let file = open_regular(&receipt).map_err(|_| refusal())?;
            let previous: PreviousRelease =
                serde_json::from_reader(BufReader::new(file)).map_err(|_| refusal())?;
            if previous.version != identity.version
                || (previous.source_identity != identity.source_identity
                    && previous.source_identity != artifact_source)
            {
                return Err(refusal());
            }
            identity.source_identity = previous.source_identity;
        }
        Ok(false) => {
            let stamp = bin_dir.join(format!(".{name}-source-sha256"));
            let previous = read_legacy_stamp(&stamp)
                .map_err(|error| format!("{name}: cannot read legacy source stamp: {error}"))?;
            let same_source = match previous.as_deref().map(str::trim) {
                Some(digest) if !digest.is_empty() => identity.artifact_sha256 == digest,
                _ => {
                    let installed_sha = file_digest(&installed).map_err(|error| {
                        format!("{name}: cannot hash installed binary: {error}")
                    })?;
                    installed_sha == identity.artifact_sha256
                        || (previous.is_none() && same_legacy_executable(candidate, &installed))
                }
            };
            if !same_source {
                return Err(refusal());
            }
            identity.source_identity = artifact_source;
        }
        Err(_) => return Err(refusal()),
    }
    Ok(identity)
}

/// Persist a receipt after the promoted binary replaces the installed inode.
pub fn write_release_identity(
    bin_dir: &Path,
    name: &str,
    identity: &ReleaseIdentity,
) -> io::Result<()> {
    require_managed_binary(name)?;
    let mut bytes = serde_json::to_vec(identity)?;
    bytes.push(b'\n');
    let receipt = bin_dir.join(format!(".{name}-release-identity.json"));
    durable_replace(&receipt, &bytes, 0o600)
}

fn require_managed_binary(name: &str) -> io::Result<()> {
    if MANAGED_BIN_VERSION_PINS.iter().any(|pin| pin.name == name) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "release receipt requires a managed binary name",
        ))
    }
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Avoid blocking if the entry is replaced with a FIFO before open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn read_legacy_stamp(path: &Path) -> io::Result<Option<String>> {
    match path.metadata() {
        Ok(metadata) if metadata.is_file() => {
            let mut stamp = String::new();
            open_regular(path)?.read_to_string(&mut stamp)?;
            Ok(Some(stamp))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn file_digest(path: &Path) -> io::Result<String> {
    digest_reader(open_regular(path)?)
}

pub(super) fn staged_file_digest(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged executable must be a regular file",
            ));
        }
        digest_reader(file)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn digest_reader(mut file: File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    digest_hex(hasher.finalize().into())
}

fn digest_hex(digest: [u8; 32]) -> io::Result<String> {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").map_err(io::Error::other)?;
    }
    Ok(hex)
}
