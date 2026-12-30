//! Bounded startup retention for an SRT monitor backlog selected by its owner.

use super::{LOCK_NAME, current_uid, validate_run_key};
use gobby_core::durable_file::FileLock;
#[cfg(target_os = "macos")]
use gobby_core::held_directory;
use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, renameat, statat, unlinkat};
use rustix::io::Errno;
use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum BacklogKind {
    Pending,
    Active,
}

pub struct RetainedBacklog {
    /// The offered source identity stays pinned while startup owns this receipt.
    pub source: File,
    pub source_name: String,
    pub retained_name: String,
}

/// Retain one complete snapshot under its source revision's name without consuming it.
/// The startup owner must have settled the predecessor and holds the monitor lock
/// across this call. Both directory descriptors must come from its admitted roots.
pub fn retain_backlog_snapshot(
    monitor: &File,
    retention: &File,
    lock: &FileLock,
    run_key: &str,
    kind: BacklogKind,
    limit: u64,
) -> io::Result<Option<RetainedBacklog>> {
    retain_with_sync(
        monitor,
        retention,
        lock,
        run_key,
        kind,
        limit,
        File::sync_all,
    )
}

fn retain_with_sync(
    monitor: &File,
    retention: &File,
    lock: &FileLock,
    run_key: &str,
    kind: BacklogKind,
    limit: u64,
    sync_directory: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<Option<RetainedBacklog>> {
    validate_run_key(run_key).map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
    check_private_directory(monitor)?;
    check_private_directory(retention)?;
    let lock_meta = lock.file().metadata()?;
    if !private_file(&lock_meta) || !still_names(monitor, LOCK_NAME, lock.file())? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unbound monitor lock",
        ));
    }
    let suffix = match kind {
        BacklogKind::Pending => "",
        BacklogKind::Active => ".active",
    };
    let source_name = format!("{run_key}.srt-backlog.jsonl{suffix}");
    let mut source = match openat(
        monitor,
        source_name.as_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let before = source.metadata()?;
    if !private_file(&before) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "untrusted monitor backlog",
        ));
    }
    let read_limit = limit.checked_add(1).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "monitor backlog limit is too large",
        )
    })?;
    if before.len() > limit {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "monitor backlog exceeds its limit",
        ));
    }

    let generation = Uuid::new_v4();
    let staged_name = format!(".{generation}.monitor-backlog.tmp");
    // A retry after the directory sync fails replaces the same revision's copy.
    // The monitor lock serializes retention and the predecessor must be settled.
    let retained_name = format!(
        "{run_key}.{:x}-{:x}-{:x}-{:x}-{:x}-{:x}.monitor-backlog.jsonl",
        before.dev(),
        before.ino(),
        before.ctime(),
        before.ctime_nsec(),
        before.mtime(),
        before.mtime_nsec(),
    );
    let mut staged = File::from(openat(
        retention,
        staged_name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| -> io::Result<()> {
        let copied = io::copy(&mut (&mut source).take(read_limit), &mut staged)?;
        let after = source.metadata()?;
        if copied != before.len()
            || !private_file(&after)
            || revision(&before) != revision(&after)
            || !still_names(monitor, &source_name, &source)?
        {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "monitor backlog changed during retention",
            ));
        }
        staged.sync_all()?;
        renameat(
            retention,
            staged_name.as_str(),
            retention,
            retained_name.as_str(),
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = unlinkat(retention, staged_name.as_str(), AtFlags::empty());
        return Err(error);
    }
    sync_directory(retention)?;
    Ok(Some(RetainedBacklog {
        source,
        source_name,
        retained_name,
    }))
}

fn check_private_directory(directory: &File) -> io::Result<()> {
    let meta = directory.metadata()?;
    if !meta.is_dir() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "untrusted monitor retention directory",
        ));
    }
    #[cfg(target_os = "macos")]
    if held_directory::has_extended_acl(directory)? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "monitor retention directory has an extended ACL",
        ));
    }
    Ok(())
}

fn private_file(meta: &Metadata) -> bool {
    meta.is_file() && meta.uid() == current_uid() && meta.mode() & 0o077 == 0 && meta.nlink() == 1
}

fn still_names(directory: &File, name: &str, file: &File) -> io::Result<bool> {
    let held = fstat(file)?;
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok((stat.st_dev, stat.st_ino) == (held.st_dev, held.st_ino)),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn revision(meta: &Metadata) -> (u64, i64, i64, i64, i64) {
    (
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[cfg(test)]
#[path = "snapshot/tests.rs"]
mod tests;
