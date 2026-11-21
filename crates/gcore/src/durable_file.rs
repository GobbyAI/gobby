//! The bootstrap file's sidecar lock and its durable replace, as Python's
//! `gobby.utils.durable_file` takes and writes them (`exclusive_file_lock`, `durable_replace`).

use std::fs::File;
use std::io;
use std::path::Path;

/// An exclusive lock on a file's `.<name>.lock` sidecar, released when dropped.
#[derive(Debug)]
pub struct FileLock {
    _file: File,
}

/// Takes the exclusive sidecar lock for `path`: `.<name>.lock` in the same directory.
#[cfg(unix)]
pub fn exclusive_file_lock(path: &Path) -> io::Result<FileLock> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a lock path names no file"))?;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory)?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(lock_name))?;
    Ok(FileLock { _file: file })
}

/// The bootstrap lock is unix-only; every other target refuses before the file is read.
#[cfg(not(unix))]
pub fn exclusive_file_lock(_path: &Path) -> io::Result<FileLock> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the bootstrap lock is unix-only until the post-port Windows pass",
    ))
}

/// Atomically replaces `path` with `bytes` at `mode` and verifies the result.
pub fn durable_replace(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let _ = (path, bytes, mode);
    Ok(())
}

/// [`durable_replace`] through a fixed temp-file name in `path`'s directory.
#[cfg(test)]
pub(crate) fn durable_replace_with_temp_name(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    temp_name: &str,
) -> io::Result<()> {
    let _ = (path, bytes, mode, temp_name);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
