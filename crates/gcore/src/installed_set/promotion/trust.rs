//! Dormant trust check for a companion's bin directory and its ancestors.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(all(test, unix))]
mod tests;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const OWNER_REASON: &str =
    "must be a directory owned by the user or root and writable only by its owner";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MISSING_REASON: &str = "bin directory does not exist";

/// Prove that no foreign writer can change the bin directory or any ancestor, and
/// return the canonical path every later operation must use.
pub(super) fn trusted_bin_dir(bin_dir: &Path) -> io::Result<PathBuf> {
    trusted_bin_dir_as(bin_dir, effective_uid())
}

/// The check for a given owner: directories owned by `owner` or root are trusted.
///
/// Every directory from `/` down to the bin directory is opened without following
/// links and judged on that open descriptor, so a link swapped into the canonical
/// chain after it was resolved refuses instead of redirecting the check.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn trusted_bin_dir_as(bin_dir: &Path, owner: u32) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    use crate::files_home::sys::{DIRECTORY_FLAGS, c_name, open_at};

    let canonical = bin_dir.canonicalize().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{}: {MISSING_REASON}", bin_dir.display()),
            )
        } else {
            error
        }
    })?;
    let names: Vec<_> = canonical
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();

    let mut path = PathBuf::from("/");
    let mut directory = open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS, 0)?;
    check_directory(&directory, &path, owner, names.is_empty())?;
    for (index, name) in names.iter().enumerate() {
        path.push(name);
        directory = open_at(
            directory.as_raw_fd(),
            &c_name(name.as_bytes())?,
            DIRECTORY_FLAGS,
            0,
        )
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ENOTDIR | libc::ELOOP) => untrusted(&path, OWNER_REASON),
            _ => error,
        })?;
        check_directory(&directory, &path, owner, index + 1 == names.len())?;
    }
    Ok(canonical)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn trusted_bin_dir_as(_bin_dir: &Path, _owner: u32) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the bin directory trust check is not supported on this platform",
    ))
}

/// A trusted directory is owned by `owner` or root and writable only by its owner.
/// An ancestor may also be a root-owned sticky directory such as `/tmp`; the bin
/// directory itself never may.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_directory(
    directory: &std::os::fd::OwnedFd,
    path: &Path,
    owner: u32,
    is_bin_dir: bool,
) -> io::Result<()> {
    use std::os::fd::AsFd;

    use crate::files_home::sys::{fstat, kind};

    let status = fstat(directory.as_fd())?;
    let uid = status.st_uid;
    let mode = status.st_mode;
    let sticky_root_ancestor = !is_bin_dir && uid == 0 && mode & libc::S_ISVTX != 0;
    if kind(&status) != libc::S_IFDIR
        || (uid != owner && uid != 0)
        || (mode & 0o022 != 0 && !sticky_root_ancestor)
    {
        return Err(untrusted(path, OWNER_REASON));
    }
    #[cfg(target_os = "macos")]
    if crate::held_directory::acl_allows_write(directory.as_fd())? {
        return Err(untrusted(
            path,
            "must not grant write access through an ACL entry",
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn untrusted(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{}: {reason}", path.display()),
    )
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and does not access caller memory.
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn effective_uid() -> u32 {
    u32::MAX
}
