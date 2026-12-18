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
    acl::require_no_write_entry(directory.as_fd(), path)?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn untrusted(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{}: {reason}", path.display()),
    )
}

/// Refuse an extended ACL that lets anyone write, delete, or change ownership or
/// security of the directory. Deny entries and read-only allow entries pass; an
/// unknown entry type or any ACL read error refuses.
#[cfg(target_os = "macos")]
mod acl {
    use std::ffi::{c_int, c_void};
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::path::Path;
    use std::ptr;

    const ACL_REASON: &str = "must not grant write access through an ACL entry";

    // Values from the macOS SDK's sys/acl.h.
    const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_ALLOW: c_int = 1;
    const ACL_EXTENDED_DENY: c_int = 2;
    const WRITE_PERMS: [c_int; 8] = [
        1 << 2,  // ACL_WRITE_DATA / ACL_ADD_FILE
        1 << 4,  // ACL_DELETE
        1 << 5,  // ACL_APPEND_DATA / ACL_ADD_SUBDIRECTORY
        1 << 6,  // ACL_DELETE_CHILD
        1 << 8,  // ACL_WRITE_ATTRIBUTES
        1 << 10, // ACL_WRITE_EXTATTRIBUTES
        1 << 12, // ACL_WRITE_SECURITY
        1 << 13, // ACL_CHANGE_OWNER
    ];

    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, entry_id: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_get_permset(entry: *mut c_void, permset: *mut *mut c_void) -> c_int;
        fn acl_get_perm_np(permset: *mut c_void, perm: c_int) -> c_int;
        fn acl_free(object: *mut c_void) -> c_int;
    }

    /// An owned ACL, released exactly once.
    struct Acl(*mut c_void);

    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from acl_get_fd_np and is released only here.
            unsafe { acl_free(self.0) };
        }
    }

    pub(super) fn require_no_write_entry(directory: BorrowedFd<'_>, path: &Path) -> io::Result<()> {
        // SAFETY: the borrowed descriptor stays open for the duration of the call.
        let raw = unsafe { acl_get_fd_np(directory.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if raw.is_null() {
            let error = io::Error::last_os_error();
            // Darwin reports ENOENT when the open object has no extended ACL.
            return if error.raw_os_error() == Some(libc::ENOENT) {
                Ok(())
            } else {
                Err(error)
            };
        }
        let acl = Acl(raw);
        let mut entry_id = ACL_FIRST_ENTRY;
        loop {
            let mut entry = ptr::null_mut();
            // SAFETY: `acl.0` is a live ACL and `entry` is writable storage for one entry.
            if unsafe { acl_get_entry(acl.0, entry_id, &mut entry) } != 0 {
                let error = io::Error::last_os_error();
                // Darwin ends the entry list with EINVAL.
                return if error.raw_os_error() == Some(libc::EINVAL) {
                    Ok(())
                } else {
                    Err(error)
                };
            }
            entry_id = ACL_NEXT_ENTRY;
            if grants_write(entry)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{}: {ACL_REASON}", path.display()),
                ));
            }
        }
    }

    /// Whether one entry is anything other than a deny or a read-only allow.
    fn grants_write(entry: *mut c_void) -> io::Result<bool> {
        let mut tag = 0;
        // SAFETY: `entry` belongs to the live ACL and `tag` is writable storage.
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
            return Err(io::Error::last_os_error());
        }
        match tag {
            ACL_EXTENDED_DENY => return Ok(false),
            ACL_EXTENDED_ALLOW => {}
            _ => return Ok(true),
        }
        let mut permset = ptr::null_mut();
        // SAFETY: `entry` belongs to the live ACL and `permset` is writable storage.
        if unsafe { acl_get_permset(entry, &mut permset) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for perm in WRITE_PERMS {
            // SAFETY: `permset` belongs to the live ACL entry.
            match unsafe { acl_get_perm_np(permset, perm) } {
                0 => {}
                1 => return Ok(true),
                _ => return Err(io::Error::last_os_error()),
            }
        }
        Ok(false)
    }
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
