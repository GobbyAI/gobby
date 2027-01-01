//! OS locks shared by native checkout mutations. Closing the last inherited descriptor releases
//! the lock, including after abrupt owner death.

use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use gobby_core::durable_file::try_exclusive_lock;
use rustix::fs::{Mode, OFlags, open};
use uuid::Uuid;

pub(crate) fn state_directory(home: &Path) -> io::Result<PathBuf> {
    let owner = rustix::process::geteuid().as_raw();
    let root = fs::symlink_metadata(home)?;
    if !root.is_dir() || root.uid() != owner || root.mode() & 0o022 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let path = home.join("checkout-merge");
    if let Err(error) = DirBuilder::new().mode(0o700).create(&path)
        && error.kind() != ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

pub(crate) fn target(home: &Path, (device, inode): (u64, u64)) -> io::Result<Option<File>> {
    let name = format!("target-{device}-{inode}.lock");
    lock(home, &name)
}

pub(crate) fn clone(home: &Path, id: Uuid) -> io::Result<Option<File>> {
    lock(home, &format!("clone-{id}.lock"))
}

fn lock(home: &Path, name: &str) -> io::Result<Option<File>> {
    let file = File::from(open(
        state_directory(home)?.join(name),
        OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(try_exclusive_lock(&file)?.then_some(file))
}
