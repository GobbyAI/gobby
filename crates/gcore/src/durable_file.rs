//! Bootstrap and export sidecar locks, and durable file replacement.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// An exclusive lock on an open file, released when dropped.
///
/// The drop unlocks before it closes. A child forked before its exec holds a copy of every open
/// file description, so a lock released only by the close would stay held until that child execs.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    /// The file that a sidecar lock guards.
    #[cfg(feature = "postgres")]
    target: Option<PathBuf>,
}

impl FileLock {
    /// Wraps a file whose exclusive lock the caller has just taken.
    pub fn from_locked(file: File) -> Self {
        Self {
            file,
            #[cfg(feature = "postgres")]
            target: None,
        }
    }

    /// Whether this is the sidecar lock that was taken for `path`.
    #[cfg(feature = "postgres")]
    pub(crate) fn guards(&self, path: &Path) -> bool {
        self.target.as_deref() == Some(path)
    }

    /// The locked file.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            // SAFETY: `flock` reads only the descriptor, which `self.file` owns and keeps open
            // here. A failed unlock leaves the close to release the lock, so it is ignored.
            let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

/// Takes the exclusive sidecar lock for `path`: `.<name>.lock` in the same directory, created
/// 0600, held with `flock(LOCK_EX)` and no timeout, so it interlocks with Python's lock.
#[cfg(unix)]
pub fn exclusive_file_lock(path: &Path) -> io::Result<FileLock> {
    let lock = exclusive_lock_file(&sibling(path, ".", ".lock")?)?;
    #[cfg(feature = "postgres")]
    let lock = {
        let mut lock = lock;
        lock.target = Some(path.to_owned());
        lock
    };
    Ok(lock)
}

/// One attempt at the lock of [`exclusive_file_lock`]: `None` while another holder has it.
#[cfg(unix)]
pub fn try_exclusive_file_lock(path: &Path) -> io::Result<Option<FileLock>> {
    let file = open_lock_file(&sibling(path, ".", ".lock")?)?;
    match try_exclusive_lock(&file) {
        Ok(true) => Ok(Some(FileLock {
            file,
            #[cfg(feature = "postgres")]
            target: Some(path.to_owned()),
        })),
        Ok(false) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(error) => Err(error),
    }
}

/// Opens or creates a lock file. A link or a special file at its path is refused before the mode
/// is set, so that nothing changes behind it.
#[cfg(unix)]
fn open_lock_file(lock_path: &Path) -> io::Result<File> {
    fs::create_dir_all(parent_of(lock_path))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock_path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the lock file must be a regular file with one link",
        ));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Opens the exact lock path at mode 0600 and holds an exclusive flock until drop.
#[cfg(unix)]
pub fn exclusive_lock_file(lock_path: &Path) -> io::Result<FileLock> {
    use std::os::fd::AsRawFd as _;

    let file = open_lock_file(lock_path)?;
    loop {
        // SAFETY: `flock` reads only the descriptor, which `file` owns and keeps open here.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(FileLock::from_locked(file));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The bootstrap lock is unix-only; every other target refuses before the file is read.
#[cfg(not(unix))]
pub fn exclusive_file_lock(path: &Path) -> io::Result<FileLock> {
    exclusive_lock_file(path)
}

/// The bootstrap lock is unix-only.
#[cfg(not(unix))]
pub fn try_exclusive_file_lock(path: &Path) -> io::Result<Option<FileLock>> {
    exclusive_lock_file(path).map(Some)
}

/// Exact-path file locking is unavailable on this platform.
#[cfg(not(unix))]
pub fn exclusive_lock_file(_lock_path: &Path) -> io::Result<FileLock> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the bootstrap lock is not supported on this platform",
    ))
}

/// Acquire the blocking sidecar lock shared with the JSONL exporter, preserving its mode.
#[cfg(unix)]
pub fn exclusive_export_file_lock(path: &Path) -> io::Result<FileLock> {
    use std::os::fd::AsRawFd as _;

    let lock_path = sibling(path, ".", ".lock")?;
    fs::create_dir_all(parent_of(path))?;
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => File::open(&lock_path)?,
        Err(error) => return Err(error),
    };
    loop {
        // SAFETY: `file` owns the open descriptor for the duration of the blocking call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(FileLock::from_locked(file));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Acquire the same one-byte sidecar lock as the Windows JSONL exporter.
#[cfg(windows)]
pub fn exclusive_export_file_lock(path: &Path) -> io::Result<FileLock> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let lock_path = sibling(path, ".", ".lock")?;
    fs::create_dir_all(parent_of(path))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    file.set_len(1)?;
    let mut overlapped = OVERLAPPED::default();
    // SAFETY: `file` owns a synchronous handle, and the offset-zero OVERLAPPED
    // structure remains live during the blocking lock of the first byte.
    if unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(FileLock::from_locked(file))
}

#[cfg(not(any(unix, windows)))]
pub fn exclusive_export_file_lock(_path: &Path) -> io::Result<FileLock> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the export lock is not supported on this platform",
    ))
}

#[cfg(all(test, unix))]
#[test]
fn export_lock_preserves_existing_mode_and_serializes() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("records.jsonl");
    let sidecar = directory.path().join(".records.jsonl.lock");
    fs::write(&sidecar, []).unwrap();
    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o400)).unwrap();
    let guard = exclusive_export_file_lock(&target).unwrap();
    let other = File::open(&sidecar).unwrap();
    assert!(!try_exclusive_lock(&other).unwrap());
    assert_eq!(
        fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
        0o400
    );
    drop(guard);
    assert!(try_exclusive_lock(&other).unwrap());
}

/// One non-blocking attempt at the exclusive lock on an open sidecar: `Ok(false)` while another
/// holder has it. Unix takes `flock(LOCK_EX | LOCK_NB)`, Python's POSIX lock; an interrupted
/// attempt returns `ErrorKind::Interrupted` for the caller's poll to count.
#[cfg(unix)]
pub fn try_exclusive_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;

    // SAFETY: `flock` reads only the descriptor, which `file` owns and keeps open here.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(false);
    }
    Err(error)
}

/// One non-blocking attempt at the exclusive lock on an open sidecar: `Ok(false)` while another
/// holder has it. Windows takes `LockFileEx` on byte range [0, 1), the byte Python's
/// `msvcrt.locking(fd, LK_NBLCK, 1)` locks at offset 0, so the two interlock.
#[cfg(windows)]
pub fn try_exclusive_lock(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped = OVERLAPPED::default();
    // SAFETY: the handle is owned by `file` and open for the call; `overlapped` is a zeroed
    // structure naming offset 0 that outlives the synchronous, fail-immediately call.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(error)
}

/// Atomically replaces `path` with `bytes` at `mode` and verifies the result: an exclusive
/// `.<name>.<uuid>.tmp` sibling is written and synced, renamed over `path` (a symlink there is
/// replaced, never written through), the directory is synced, and the file is read back.
pub fn durable_replace(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let temp = sibling(
        path,
        ".",
        &format!(".{}.tmp", uuid::Uuid::new_v4().simple()),
    )?;
    replace_through(path, bytes, mode, &temp)
}

/// [`durable_replace`] through a fixed temp-file name in `path`'s directory.
#[cfg(test)]
pub(crate) fn durable_replace_with_temp_name(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    temp_name: &str,
) -> io::Result<()> {
    replace_through(path, bytes, mode, &parent_of(path).join(temp_name))
}

fn replace_through(path: &Path, bytes: &[u8], mode: u32, temp: &Path) -> io::Result<()> {
    fs::create_dir_all(parent_of(path))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(mode);
    #[cfg(not(unix))]
    let _ = mode;
    // An existing entry, a symlink included, fails here; it is not ours, so no guard removes it.
    let mut file = options.open(temp)?;
    let _guard = TempGuard(temp);
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    fs::rename(temp, path)?;
    #[cfg(unix)]
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent_of(path))?
        .sync_all()?;

    if fs::read(path)? != bytes {
        return Err(io::Error::other(format!(
            "Durable replacement readback mismatch for {}",
            path.display()
        )));
    }
    Ok(())
}

/// Unlinks the temp file on every exit path; a missing file is the renamed success case.
struct TempGuard<'a>(&'a Path);

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// `path`'s directory; a bare file name lives in the current directory.
fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// `<dir>/<prefix><name><suffix>` for `path`'s file name.
fn sibling(path: &Path, prefix: &str, suffix: &str) -> io::Result<PathBuf> {
    let name: &OsStr = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a path names no file"))?;
    let mut sibling = OsString::from(prefix);
    sibling.push(name);
    sibling.push(suffix);
    Ok(parent_of(path).join(sibling))
}

#[cfg(all(test, unix))]
mod tests;
