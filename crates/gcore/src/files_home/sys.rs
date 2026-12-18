//! The descriptor-relative system calls files_home and the personal marker are built on. Each
//! wrapper owns any descriptor it returns, so a refusal closes what it opened when it drops.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, IntoRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::ptr::NonNull;

use uuid::Uuid;

use super::Identity;

/// The flags every files_home directory is opened with.
pub(crate) const DIRECTORY_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// The flags a fresh private temp file is created with.
pub(crate) const TEMP_FLAGS: libc::c_int =
    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// `bytes` as a C string, refusing an interior NUL.
pub(crate) fn c_name(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes)
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path holds a NUL byte"))
}

/// `openat(directory, name, flags, mode)`, owning the descriptor it returns.
pub(crate) fn open_at(
    directory: RawFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    // SAFETY: `name` is a NUL-terminated string that outlives the call, and `directory` is
    // AT_FDCWD or a descriptor the caller holds open for the call.
    let fd = unsafe { libc::openat(directory, name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fstat` of an open descriptor.
pub(crate) fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open for the call and `status` is writable storage for one `stat`.
    if unsafe { libc::fstat(fd.as_raw_fd(), status.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` returned 0, so it filled `status`.
    Ok(unsafe { status.assume_init() })
}

/// Whether the open object carries an extended ACL, which can grant access its mode bits deny.
#[cfg(target_os = "macos")]
pub(crate) fn has_extended_acl(fd: BorrowedFd<'_>) -> io::Result<bool> {
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }

    // SAFETY: the borrowed descriptor stays open for the duration of the call.
    let acl = unsafe { acl_get_fd(fd.as_raw_fd()) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        // Darwin reports ENOENT when the open object has no extended ACL.
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // SAFETY: acl_get_fd returned an owned ACL, which this call releases exactly once.
    unsafe { acl_free(acl) };
    Ok(true)
}

/// `fstatat(directory, name, AT_SYMLINK_NOFOLLOW)`: the entry itself, never a symlink's target.
pub(crate) fn stat_at(directory: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated, `directory` is AT_FDCWD or an open directory descriptor,
    // and `status` is writable storage for one `stat`.
    let code = unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            status.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if code != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` returned 0, so it filled `status`.
    Ok(unsafe { status.assume_init() })
}

/// An entry's (dev, ino), as `std::os::unix::fs::MetadataExt` reads them.
// `dev_t` is `i32` on macOS and `u64` on Linux, so the cast is needed on one and a no-op on the
// other.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn identity(status: &libc::stat) -> Identity {
    Identity {
        dev: status.st_dev as u64,
        ino: status.st_ino,
    }
}

/// The file type bits of `status`.
pub(crate) fn kind(status: &libc::stat) -> libc::mode_t {
    status.st_mode & libc::S_IFMT
}

/// `mkdirat(directory, name, 0700)`.
pub(crate) fn mkdir_at(directory: RawFd, name: &CStr) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `directory` is an open directory descriptor.
    match unsafe { libc::mkdirat(directory, name.as_ptr(), 0o700) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `mkdirat(directory, name, mode)`; the process umask applies.
pub(crate) fn mkdir_at_mode(directory: RawFd, name: &CStr, mode: libc::mode_t) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `directory` is an open directory descriptor.
    match unsafe { libc::mkdirat(directory, name.as_ptr(), mode) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `renameat(from_dir, from, to_dir, to)`, which replaces any entry at `to`.
pub(crate) fn rename_at(from_dir: RawFd, from: &CStr, to_dir: RawFd, to: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and both descriptors are open directories.
    match unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A rename that refuses with `EEXIST` when `to` is taken, instead of replacing it.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) fn rename_no_replace(
    from_dir: RawFd,
    from: &CStr,
    to_dir: RawFd,
    to: &CStr,
) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and both descriptors are open directories.
    let code = unsafe {
        libc::renameatx_np(
            from_dir,
            from.as_ptr(),
            to_dir,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    match code {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A rename that refuses with `EEXIST` when `to` is taken, instead of replacing it.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn rename_no_replace(
    from_dir: RawFd,
    from: &CStr,
    to_dir: RawFd,
    to: &CStr,
) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and both descriptors are open directories;
    // `renameat2` takes exactly these five arguments.
    let code = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir,
            from.as_ptr(),
            to_dir,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    match code {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// No no-replace rename is known here, so a restore always fails and the entry stays parked,
/// which never loses it.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
)))]
pub(crate) fn rename_no_replace(
    _from_dir: RawFd,
    _from: &CStr,
    _to_dir: RawFd,
    _to: &CStr,
) -> io::Result<()> {
    Err(io::Error::from(ErrorKind::Unsupported))
}

/// `linkat(from_dir, from, to_dir, to)`, which refuses with `EEXIST` when `to` is taken and never
/// follows a symlink. Its one caller is the capability signing key, which builds with
/// `route-family`.
#[cfg(feature = "route-family")]
pub(crate) fn link_at(from_dir: RawFd, from: &CStr, to_dir: RawFd, to: &CStr) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and both descriptors are open directories.
    match unsafe { libc::linkat(from_dir, from.as_ptr(), to_dir, to.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `unlinkat(directory, name, flags)`.
pub(crate) fn unlink_at(directory: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `directory` is an open directory descriptor.
    match unsafe { libc::unlinkat(directory, name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `fsync` of a directory descriptor.
pub(crate) fn sync_directory(directory: &OwnedFd) -> io::Result<()> {
    File::from(directory.try_clone()?).sync_all()
}

pub(super) struct DirectoryStream {
    stream: NonNull<libc::DIR>,
    done: bool,
}

// SAFETY: the stream has one owner, and only exclusive access can read or close it.
unsafe impl Send for DirectoryStream {}

impl DirectoryStream {
    pub(super) fn open(directory: OwnedFd) -> io::Result<Self> {
        let fd = directory.into_raw_fd();
        // SAFETY: `fd` is an owned directory descriptor. `fdopendir` takes ownership on success.
        let stream = unsafe { libc::fdopendir(fd) };
        let Some(stream) = NonNull::new(stream) else {
            let error = io::Error::last_os_error();
            // SAFETY: on failure the descriptor remains ours, and this closes it once.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
            return Err(error);
        };
        Ok(Self {
            stream,
            done: false,
        })
    }

    pub(super) fn next_name(&mut self) -> io::Result<Option<OsString>> {
        while !self.done {
            // SAFETY: errno is thread-local. This stream is valid and accessed exclusively.
            let entry = unsafe {
                *errno_location() = 0;
                libc::readdir(self.stream.as_ptr())
            };
            if entry.is_null() {
                self.done = true;
                let error = io::Error::last_os_error();
                return match error.raw_os_error() {
                    Some(0) | None => Ok(None),
                    Some(_) => Err(error),
                };
            }
            // SAFETY: the returned entry has a NUL-terminated name valid until the next read.
            let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if bytes != b"." && bytes != b".." {
                return Ok(Some(OsStr::from_bytes(bytes).to_os_string()));
            }
        }
        Ok(None)
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: the stream owns its descriptor, and only this Drop closes it.
        unsafe { libc::closedir(self.stream.as_ptr()) };
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly"
))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "linux", target_os = "redox", target_os = "fuchsia"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__errno() }
}

/// The entry names in `directory`, read through a duplicate of its descriptor; `.` and `..` are
/// left out.
pub(crate) fn list_directory(directory: &OwnedFd) -> io::Result<Vec<String>> {
    let duplicate = directory.try_clone()?.into_raw_fd();
    // SAFETY: `duplicate` is an open directory descriptor this function owns; `fdopendir` takes
    // ownership of it on success.
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `duplicate` is still owned here and is closed once.
        drop(unsafe { OwnedFd::from_raw_fd(duplicate) });
        return Err(error);
    }
    // SAFETY: `stream` is a valid directory stream; the duplicate shares its offset with the
    // held descriptor, so it is rewound before reading.
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    loop {
        // SAFETY: `stream` is a valid directory stream used only by this thread.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `readdir` returned a valid entry whose `d_name` is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let name = name.to_string_lossy();
        if name != "." && name != ".." {
            names.push(name.into_owned());
        }
    }
    // SAFETY: `stream` is valid, and `closedir` also closes the duplicate it owns.
    unsafe { libc::closedir(stream) };
    names.sort();
    Ok(names)
}

/// Opens `name` below `parent` as a directory without following a symlink, creating it 0700
/// first when it is absent. Its one caller is the personal marker, which builds with `postgres`.
#[cfg(feature = "postgres")]
pub(crate) fn open_or_create_directory(parent: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    open_or_create_directory_with(parent, name, || {})
}

/// `open_or_create_directory`, calling `before_create` after the open finds no entry and before
/// the `mkdirat`, the window in which a concurrent caller may create the same name. A `mkdirat`
/// that finds the name taken falls through to the same reopen, so a directory that caller
/// created is opened while a symlink or non-directory planted there is still refused.
pub(crate) fn open_or_create_directory_with(
    parent: RawFd,
    name: &CStr,
    before_create: impl FnOnce(),
) -> io::Result<OwnedFd> {
    match open_at(parent, name, DIRECTORY_FLAGS, 0) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            before_create();
            match mkdir_at(parent, name) {
                Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            open_at(parent, name, DIRECTORY_FLAGS, 0)
        }
        opened => opened,
    }
}

/// A fresh private temp name for `name`: `.{name}.{uuid}.tmp`, as Python's `_durable_replace_at`
/// names it.
pub(crate) fn temp_name(name: &str) -> io::Result<CString> {
    c_name(format!(".{name}.{}.tmp", Uuid::new_v4().simple()).as_bytes())
}

/// A fresh 0600 temp file in `directory` holding `content`, fsynced and renamed over `name`,
/// then the directory fsynced. The temp file is removed when any step fails. Its one caller is
/// the personal marker, which builds with `postgres`.
#[cfg(feature = "postgres")]
pub(crate) fn durable_replace_at(
    directory: &OwnedFd,
    name: &str,
    content: &[u8],
) -> io::Result<()> {
    use std::io::Write as _;

    let tmp = temp_name(name)?;
    let target = c_name(name.as_bytes())?;
    let fd = directory.as_raw_fd();
    let mut file = File::from(open_at(fd, &tmp, TEMP_FLAGS, 0o600)?);
    let published = file
        .write_all(content)
        .and_then(|()| file.sync_all())
        .and_then(|()| rename_at(fd, &tmp, fd, &target))
        .and_then(|()| sync_directory(directory));
    if published.is_err() {
        let _ = unlink_at(fd, &tmp, 0);
    }
    published
}
