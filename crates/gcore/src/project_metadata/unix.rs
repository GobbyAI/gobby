//! The guard's Unix opens, marker writes, flock attempt, recovery scan and stale-temp sweep.
//!
//! `.gobby` is opened with `O_NOFOLLOW`. Opens and marker mutations use the held directory
//! descriptor. Existing objects are classified with `fstat` before they are used.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::ptr::NonNull;

use super::{Metadata, MetadataRefusal, classify_entries};

/// The admitted `.gobby` directory descriptor.
pub(super) type Dir = File;

const SIDECAR: &CStr = c".project.json.lock";
const GOBBY: &CStr = c".gobby";
const METADATA: &CStr = c"project.json";
const RECOVERY: &CStr = c".project-update-recovery";
const TEMP_PREFIX: &[u8] = b".project.json.";
const TEMP_SUFFIX: &[u8] = b".tmp";

/// Opens `.gobby` without following a final symlink: `None` only when it does not exist.
pub(super) fn open_gobby(path: &Path) -> Result<Option<Dir>, MetadataRefusal> {
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| MetadataRefusal::Unreadable(io::ErrorKind::InvalidInput))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let dir = match open_retrying(|| {
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        unsafe { libc::open(name.as_ptr(), flags | libc::O_CLOEXEC) }
    }) {
        Ok(fd) => File::from(fd),
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP | libc::ENOTDIR) => Err(MetadataRefusal::DirectoryInvalid),
                _ => Err(MetadataRefusal::Unreadable(error.kind())),
            };
        }
    };
    let meta = dir
        .metadata()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if !meta.is_dir() {
        return Err(MetadataRefusal::DirectoryInvalid);
    }
    Ok(Some(dir))
}

pub(super) fn create_or_open_gobby(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let anchor = checkout.as_fd();
    // SAFETY: the checkout descriptor and static NUL-terminated component are live.
    if unsafe { libc::mkdirat(anchor.as_raw_fd(), GOBBY.as_ptr(), 0o755) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(MetadataRefusal::Unreadable(error.kind()));
        }
    }
    let dir = open_writable_gobby_in(checkout)?;
    // Sync even on EEXIST, when another initializer might have just created the entry.
    checkout
        .sync_all()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(dir)
}

pub(super) fn open_writable_gobby_in(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let dir = open_gobby_in(checkout)?;
    require_private_writer(&dir).map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(dir)
}

fn open_gobby_in(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    openat(checkout.as_fd(), GOBBY, flags, 0)
        .map(File::from)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => MetadataRefusal::DirectoryInvalid,
            _ => MetadataRefusal::Unreadable(error.kind()),
        })
}

pub(super) fn is_current_gobby(checkout: &File, held: &Dir) -> Result<bool, MetadataRefusal> {
    let identity = |directory: &Dir| {
        directory
            .metadata()
            .map(|metadata| (metadata.dev(), metadata.ino()))
            .map_err(|error| MetadataRefusal::Unreadable(error.kind()))
    };
    let current = match open_gobby_in(checkout) {
        Ok(current) => current,
        Err(
            MetadataRefusal::Unreadable(io::ErrorKind::NotFound)
            | MetadataRefusal::DirectoryInvalid,
        ) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    Ok(identity(held)? == identity(&current)?)
}

/// Opens or creates the sidecar and validates it before any mode change: a regular file of the
/// effective uid with one link. Its mode is then set to 0600, as Python's `os.fchmod` does.
pub(super) fn open_sidecar(dir: &Dir) -> Result<File, MetadataRefusal> {
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let sidecar = openat(dir.as_fd(), SIDECAR, flags, 0o600)
        .map(File::from)
        .map_err(|_| MetadataRefusal::LockInvalid)?;
    let meta = sidecar
        .metadata()
        .map_err(|_| MetadataRefusal::LockInvalid)?;
    if !meta.is_file() || meta.uid() != effective_uid() || meta.nlink() != 1 {
        return Err(MetadataRefusal::LockInvalid);
    }
    if meta.mode() & 0o7777 != 0o600 {
        sidecar
            .set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| MetadataRefusal::LockInvalid)?;
    }
    Ok(sidecar)
}

/// Unlocks the sidecar before its descriptor closes. A child forked before its exec holds a copy
/// of every open file description, so a flock released only by the close would stay held until
/// that child execs.
pub(super) fn release(sidecar: &File) {
    // SAFETY: `flock` reads only the descriptor, which `sidecar` owns and keeps open here. A
    // failed unlock leaves the close to release the lock, so it is ignored.
    let _ = unsafe { libc::flock(sidecar.as_raw_fd(), libc::LOCK_UN) };
}

/// Checks `.project-update-recovery` under the held lock: absent or an empty owner-only 0700
/// directory permits access; any entry is pending evidence; anything else is invalid.
pub(super) fn check_recovery(dir: &Dir) -> Result<(), MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let recovery = match openat(dir.as_fd(), RECOVERY, flags, 0) {
        Ok(fd) => File::from(fd),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
        Err(_) => return Err(MetadataRefusal::RecoveryInvalid),
    };
    let meta = recovery
        .metadata()
        .map_err(|_| MetadataRefusal::RecoveryInvalid)?;
    if !meta.is_dir() || meta.uid() != effective_uid() || meta.mode() & 0o7777 != 0o700 {
        return Err(MetadataRefusal::RecoveryInvalid);
    }
    // The stream lists a `dup` of the validated descriptor, which this guard opened fresh.
    let mut stream = recovery
        .as_fd()
        .try_clone_to_owned()
        .and_then(DirStream::open)
        .map_err(|_| MetadataRefusal::RecoveryInvalid)?;
    let outcome = classify_entries(stream.by_ref());
    let closed = stream.close();
    outcome?;
    closed.map_err(|_| MetadataRefusal::RecoveryInvalid)
}

/// Opens project.json relative to the held directory without following a final symlink or
/// waiting on a FIFO, classifies the open object, sweeps a stale marker temp link when it is
/// multiply linked, and reads it. `None` when it does not exist.
pub(super) fn read_metadata(dir: &Dir) -> Result<Option<Vec<u8>>, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let mut file = match openat(dir.as_fd(), METADATA, flags, 0) {
        Ok(fd) => File::from(fd),
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(MetadataRefusal::MetadataInvalid),
                _ => Err(MetadataRefusal::Unreadable(error.kind())),
            };
        }
    };
    let meta = file
        .metadata()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if !meta.is_file() {
        return Err(MetadataRefusal::MetadataInvalid);
    }
    if meta.nlink() != 1 {
        sweep(dir.as_fd(), &file, || dir.sync_all())?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(Some(bytes))
}

#[derive(Clone, Copy)]
pub(super) enum ExistingMarker {
    Keep,
    Replace,
}

pub(super) fn store_metadata(
    dir: &Dir,
    marker: &Metadata,
    existing: ExistingMarker,
) -> io::Result<bool> {
    require_private_writer(dir)?;
    let mut bytes = serde_json::to_vec_pretty(marker).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let name = CString::new(format!(".project.json.{}.tmp", uuid::Uuid::new_v4()))
        .map_err(io::Error::other)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    let mut staged = File::from(openat(dir.as_fd(), &name, flags, 0o600)?);
    let install = (|| {
        staged.set_permissions(Permissions::from_mode(0o600))?;
        staged.write_all(&bytes)?;
        staged.sync_all()?;
        install_metadata(dir, &name, existing)
    })();

    // After linking, keep the staging name until the published name is durable. A crash
    // before cleanup leaves the same two names that `read_metadata` already knows how to sweep.
    if matches!(install, Ok(true)) {
        dir.sync_all()?;
        if matches!(existing, ExistingMarker::Replace) {
            return Ok(true);
        }
    }
    let cleanup = unlink(dir, &name);
    let installed = install?;
    cleanup?;
    if installed {
        dir.sync_all()?;
    }
    Ok(installed)
}

fn install_metadata(dir: &Dir, staged: &CStr, existing: ExistingMarker) -> io::Result<bool> {
    let fd = dir.as_raw_fd();
    // SAFETY: Both names are NUL-terminated single components on the open directory fd.
    let result = unsafe {
        match existing {
            ExistingMarker::Keep => libc::linkat(fd, staged.as_ptr(), fd, METADATA.as_ptr(), 0),
            ExistingMarker::Replace => libc::renameat(fd, staged.as_ptr(), fd, METADATA.as_ptr()),
        }
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if matches!(existing, ExistingMarker::Keep) && error.kind() == io::ErrorKind::AlreadyExists {
        Ok(false)
    } else {
        Err(error)
    }
}

pub(super) fn remove_metadata(dir: &Dir) -> io::Result<()> {
    require_private_writer(dir)?;
    unlink(dir, METADATA)?;
    dir.sync_all()
}

/// Verify authority over the held directory entries before using pathname operations on them.
fn require_private_writer(dir: &Dir) -> io::Result<()> {
    let metadata = dir.metadata()?;
    if metadata.uid() != effective_uid() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "project metadata writes require a directory writable only by its owner",
        ));
    }
    #[cfg(target_os = "macos")]
    require_no_acl(dir.as_fd())?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn require_no_acl(dir: BorrowedFd<'_>) -> io::Result<()> {
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }

    // SAFETY: the borrowed descriptor stays open for the duration of the call.
    let acl = unsafe { acl_get_fd(dir.as_raw_fd()) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        // Darwin reports ENOENT when the open object has no extended ACL.
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: acl_get_fd returned an owned ACL, which this call releases exactly once.
    unsafe { acl_free(acl) };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "project metadata writes require a directory without an extended ACL",
    ))
}

fn unlink(dir: &Dir, name: &CStr) -> io::Result<()> {
    // SAFETY: `dir` is open and `name` is a NUL-terminated component relative to it.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Removes `.project.json.*.tmp` links to the open project.json `metadata` from the held
/// `.gobby` directory `dir`, after `sync_dir` makes the surviving entry durable, and succeeds
/// only if project.json is then singly linked.
pub(super) fn sweep(
    dir: BorrowedFd<'_>,
    metadata: &File,
    sync_dir: impl FnOnce() -> io::Result<()>,
) -> Result<(), MetadataRefusal> {
    let invalid = |_: io::Error| MetadataRefusal::MetadataInvalid;
    let target = fstat(metadata.as_fd()).map_err(invalid)?;
    // A fresh descriptor per sweep, so no stream shares another's directory offset.
    let listing = openat(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0).map_err(invalid)?;
    let mut stream = DirStream::open(listing).map_err(invalid)?;
    let mut matching = Vec::new();
    let scanned = stream.by_ref().try_for_each(|entry| {
        let name = entry?;
        if !is_marker_temp(&name) {
            return Ok(());
        }
        let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
        match fstatat(dir, &name) {
            Ok(found) => {
                let regular = found.st_mode & libc::S_IFMT == libc::S_IFREG;
                if regular && found.st_dev == target.st_dev && found.st_ino == target.st_ino {
                    matching.push(name);
                }
                Ok(())
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(error) => Err(error),
        }
    });
    let closed = stream.close();
    scanned.map_err(invalid)?;
    closed.map_err(invalid)?;

    if !matching.is_empty() {
        sync_dir().map_err(invalid)?;
        for name in &matching {
            // SAFETY: `dir` is an open directory descriptor and `name` a NUL-terminated name.
            if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(MetadataRefusal::MetadataInvalid);
                }
            }
        }
    }
    if fstat(metadata.as_fd()).map_err(invalid)?.st_nlink != 1 {
        return Err(MetadataRefusal::MetadataInvalid);
    }
    Ok(())
}

/// `.project.json.<random>.tmp`, the `tempfile.mkstemp` name Python's marker publication uses.
fn is_marker_temp(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > TEMP_PREFIX.len() + TEMP_SUFFIX.len()
        && bytes.starts_with(TEMP_PREFIX)
        && bytes.ends_with(TEMP_SUFFIX)
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Runs an open call until it returns a descriptor or fails with anything but `EINTR`.
fn open_retrying(mut open: impl FnMut() -> libc::c_int) -> io::Result<OwnedFd> {
    loop {
        let fd = open();
        if fd >= 0 {
            // SAFETY: `fd` was just returned open by the call and nothing else owns it.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// `openat(dir, name, flags | O_CLOEXEC, mode)`, retried on `EINTR`.
fn openat(
    dir: BorrowedFd<'_>,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    open_retrying(|| {
        // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated name, both alive here.
        unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode,
            )
        }
    })
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `stat` is writable storage for one `stat` structure.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `fstat` filled the structure.
    Ok(unsafe { stat.assume_init() })
}

/// `fstatat(dir, name, AT_SYMLINK_NOFOLLOW)`.
fn fstatat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` is open, `name` is NUL-terminated and `stat` is writable storage.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `fstatat` filled the structure.
    Ok(unsafe { stat.assume_init() })
}

/// A `readdir` stream over a directory descriptor it owns, closed by [`DirStream::close`].
struct DirStream {
    dir: NonNull<libc::DIR>,
    done: bool,
}

impl DirStream {
    /// `fdopendir` on `fd`, which the stream then owns.
    fn open(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is an open directory descriptor; on success the stream owns it.
        let dir = unsafe { libc::fdopendir(raw) };
        match NonNull::new(dir) {
            Some(dir) => Ok(Self { dir, done: false }),
            None => {
                let error = io::Error::last_os_error();
                // SAFETY: `fdopendir` failed, so `raw` is still ours to close.
                drop(unsafe { OwnedFd::from_raw_fd(raw) });
                Err(error)
            }
        }
    }

    /// `closedir`, reporting its error.
    fn close(self) -> io::Result<()> {
        let dir = self.dir;
        std::mem::forget(self);
        // SAFETY: `dir` is an open stream that nothing uses after this call.
        if unsafe { libc::closedir(dir.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Iterator for DirStream {
    type Item = io::Result<OsString>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        set_errno(0);
        // SAFETY: `self.dir` is an open stream used by this thread only.
        let entry = unsafe { libc::readdir(self.dir.as_ptr()) };
        if entry.is_null() {
            self.done = true;
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(0) | None => None,
                Some(_) => Some(Err(error)),
            };
        }
        // SAFETY: a non-null `readdir` result points at an entry whose `d_name` is
        // NUL-terminated and valid until the next call on this stream.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        Some(Ok(OsStr::from_bytes(name.to_bytes()).to_os_string()))
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.dir` is an open stream; `close` forgets the stream instead of dropping.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// Sets this thread's `errno`, so a null `readdir` result can be told apart from an error.
fn set_errno(value: libc::c_int) {
    // SAFETY: the errno location is this thread's own, valid for the thread's lifetime.
    unsafe { *errno_location() = value };
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly"
))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__error` takes no arguments and returns this thread's errno location.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "linux", target_os = "redox", target_os = "fuchsia"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno_location` takes no arguments and returns this thread's errno location.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno` takes no arguments and returns this thread's errno location.
    unsafe { libc::__errno() }
}
