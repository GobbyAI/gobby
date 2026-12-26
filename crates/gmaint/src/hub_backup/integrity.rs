use std::{
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::manifest::ArtifactRecord;

#[cfg(unix)]
use {
    gobby_core::checkout_paths::{PathError, Target},
    rustix::{
        fd::OwnedFd,
        fs::{self, Mode, OFlags},
        io::Errno,
    },
};

#[cfg(unix)]
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(unix)]
pub(super) fn target(path: &Path) -> io::Result<Target> {
    let path = std::path::absolute(path)?;
    let root = fs::open("/", DIR_FLAGS, Mode::empty())?;
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    Target::below(&root, relative).map_err(path_error)
}

#[cfg(unix)]
pub(super) fn path_error(error: PathError) -> io::Error {
    match error {
        PathError::Outside => io::Error::new(io::ErrorKind::InvalidInput, "unsafe backup path"),
        PathError::Missing => io::Error::from(io::ErrorKind::NotFound),
        PathError::Denied => io::Error::from(io::ErrorKind::PermissionDenied),
        PathError::Unopened(error) => error.into(),
    }
}

pub fn open_regular_binary(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        open_single_link(target(path)?)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

#[cfg(unix)]
fn open_single_link(target: Target) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;

    let file = target.open_file().map_err(path_error)?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "backup file must have one link",
        ));
    }
    Ok(file)
}

pub fn open_exclusive_binary(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        let (parent, name) = target(path)?.parent().map_err(path_error)?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(fs::openat(parent, name, flags, Mode::RUSR | Mode::WUSR)?.into())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Makes the new file `path` in the backup, and its directory when that is missing.
pub(super) fn create_artifact(root: &Path, path: &str) -> io::Result<File> {
    let path = root.join(path);
    #[cfg(unix)]
    open_or_create_parent(parent_and_name(&path)?.0)?;
    open_exclusive_binary(&path)
}

pub fn file_digest(path: &Path) -> io::Result<(String, u64)> {
    digest_reader(open_regular_binary(path)?)
}

pub(crate) fn digest_reader(mut source: impl Read) -> io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0; 8192];
    loop {
        let count = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        size += count as u64;
    }
    Ok((hex_digest(&digest.finalize()), size))
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    output
}

pub fn artifact_integrity_errors(root: &Path, artifacts: &[ArtifactRecord]) -> Vec<String> {
    let mut errors = Vec::new();
    for artifact in artifacts {
        let relative = Path::new(&artifact.path);
        if !safe_artifact_path(relative) {
            errors.push(format!("unsafe backup artifact path: {:?}", artifact.path));
            continue;
        }
        let (hash, size) = match file_digest(&root.join(relative)) {
            Ok(digest) => digest,
            Err(error) => {
                errors.push(format!(
                    "cannot read backup artifact {:?}: {error}",
                    artifact.path
                ));
                continue;
            }
        };
        if size != artifact.size_bytes {
            errors.push(format!("artifact size mismatch for {:?}", artifact.path));
        }
        if hash != artifact.sha256 {
            errors.push(format!("artifact sha256 mismatch for {:?}", artifact.path));
        }
    }
    errors
}

pub fn verify_artifacts(root: &Path, artifacts: &[ArtifactRecord]) -> io::Result<()> {
    let errors = artifact_integrity_errors(root, artifacts);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            errors.join("; "),
        ))
    }
}

fn safe_artifact_path(path: &Path) -> bool {
    path.file_name().is_some()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(unix)]
fn open_or_create_parent(path: &Path) -> io::Result<OwnedFd> {
    let path = std::path::absolute(path)?;
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    let mut current = fs::open("/", DIR_FLAGS, Mode::empty())?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe backup directory",
            ));
        };
        current = match fs::openat(&current, name, DIR_FLAGS, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) => {
                match fs::mkdirat(&current, name, Mode::RWXU) {
                    Ok(()) => fs::fsync(&current)?,
                    Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                fs::openat(&current, name, DIR_FLAGS, Mode::empty())?
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(current)
}

pub fn create_staging_directory(final_root: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let final_root = std::path::absolute(final_root)?;
        let (parent, name) = parent_and_name(&final_root)?;
        let fd = open_or_create_parent(parent)?;
        match fs::statat(&fd, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "backup output exists",
                ));
            }
        }
        let mut staging = std::ffi::OsString::from(".");
        staging.push(name);
        staging.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
        fs::mkdirat(&fd, &staging, Mode::RWXU)?;
        Ok(parent.join(staging))
    }
    #[cfg(not(unix))]
    {
        let _ = final_root;
        Err(unsupported())
    }
}

#[cfg(unix)]
fn parent_and_name(path: &Path) -> io::Result<(&Path, &std::ffi::OsStr)> {
    path.parent().zip(path.file_name()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup output requires a directory name",
        )
    })
}

/// Publish a synced backup without replacing an existing destination.
///
/// The caller must exclude mutations to the trusted parent and staging name from
/// validation through rename. An error after rename can leave the final directory
/// published. Reconcile the destination, its manifest and artifacts, and parent
/// durability before retrying. Preserve a directory that was already published.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub fn publish_staged_backup(staging: &Path, final_root: &Path) -> io::Result<()> {
    let staging = std::path::absolute(staging)?;
    let final_root = std::path::absolute(final_root)?;
    let (parent, name) = parent_and_name(&final_root)?;
    let (staging_parent, staging_name) = parent_and_name(&staging)?;
    if staging_parent != parent || staging_name == name {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup staging must be a distinct sibling",
        ));
    }
    let parent = target(parent)?.directory().map_err(path_error)?;
    let staged = fs::openat(&parent, staging_name, DIR_FLAGS, Mode::empty())?;
    fsync_tree(&staged)?;
    let held = fs::fstat(&staged)?;
    let named = fs::statat(&parent, staging_name, fs::AtFlags::SYMLINK_NOFOLLOW)?;
    if held.st_dev != named.st_dev || held.st_ino != named.st_ino {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "backup staging changed before publication",
        ));
    }
    fs::renameat_with(
        &parent,
        staging_name,
        &parent,
        name,
        fs::RenameFlags::NOREPLACE,
    )?;
    fs::fsync(&parent)?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn fsync_tree(directory: &OwnedFd) -> io::Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    for entry in fs::Dir::read_from(directory)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let stat = fs::statat(directory, name, fs::AtFlags::SYMLINK_NOFOLLOW)?;
        let target = Target::below(directory, Path::new(name)).map_err(path_error)?;
        match fs::FileType::from_raw_mode(stat.st_mode) {
            fs::FileType::Directory => fsync_tree(&target.directory().map_err(path_error)?)?,
            fs::FileType::RegularFile => open_single_link(target)?.sync_all()?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsafe backup staging entry",
                ));
            }
        }
    }
    fs::fsync(directory)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
pub fn publish_staged_backup(_staging: &Path, _final_root: &Path) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "secure backup filesystem operation is unavailable",
    )
}
