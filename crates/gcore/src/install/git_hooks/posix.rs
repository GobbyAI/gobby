use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, fstat, linkat, mkdirat, open, openat, renameat, statat,
    unlinkat,
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub(super) type FileId = (u64, u64);

pub(super) fn id(file: &File) -> io::Result<FileId> {
    let stat = file.metadata()?;
    Ok((stat.dev(), stat.ino()))
}

pub(super) fn require_owner(file: &File) -> io::Result<()> {
    // SAFETY: geteuid has no arguments or memory safety preconditions.
    let owner = unsafe { libc::geteuid() };
    if file.metadata()?.uid() != owner {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "foreign owner",
        ));
    }
    Ok(())
}

pub(super) fn directory(path: &Path) -> io::Result<File> {
    Ok(open(path, DIRECTORY, Mode::empty())?.into())
}

pub(super) fn child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?.into())
}

pub(super) fn make_child_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    Ok(mkdirat(parent, name, Mode::from_raw_mode(0o777))?)
}

pub(super) fn read_file(parent: &File, name: &OsStr) -> io::Result<File> {
    let expected = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(expected.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let file = File::from(openat(parent, name, READ_FILE, Mode::empty())?);
    let held = fstat(&file)?;
    if FileType::from_raw_mode(held.st_mode) != FileType::RegularFile
        || (held.st_dev, held.st_ino) != (expected.st_dev, expected.st_ino)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file changed during open",
        ));
    }
    Ok(file)
}

pub(super) fn create_file(parent: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(openat(parent, name, flags, Mode::from_raw_mode(mode))?.into())
}

pub(super) fn rename(
    parent: &File,
    _staged: &File,
    stage_name: &OsStr,
    name: &OsStr,
    replace: bool,
) -> io::Result<()> {
    if replace {
        renameat(parent, stage_name, parent, name)?;
    } else {
        linkat(parent, stage_name, parent, name, AtFlags::empty())?;
        unlinkat(parent, stage_name, AtFlags::empty())?;
    }
    Ok(())
}

pub(super) fn remove(parent: &File, name: &OsStr, _file: &File) -> io::Result<()> {
    Ok(unlinkat(parent, name, AtFlags::empty())?)
}
