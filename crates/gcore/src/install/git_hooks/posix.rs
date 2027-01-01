use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RawMode, fstat, linkat, mkdirat, open, openat, renameat,
    statat, unlinkat,
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const REGULAR: OFlags = OFlags::NOFOLLOW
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

#[cfg(target_os = "macos")]
pub(super) fn system_git_path(path: &Path) -> io::Result<std::borrow::Cow<'_, Path>> {
    use std::fs;

    for name in ["etc", "tmp", "var"] {
        let alias = Path::new("/").join(name);
        let Ok(rest) = path.strip_prefix(&alias) else {
            continue;
        };
        let before = super::at(&alias, fs::symlink_metadata(&alias))?;
        if !before.is_symlink() {
            return Ok(path.into());
        }
        let target = Path::new("/").join(super::at(&alias, fs::read_link(&alias))?);
        let after = super::at(&alias, fs::symlink_metadata(&alias))?;
        let expected = Path::new("/private").join(name);
        if target != expected
            || before.uid() != 0
            || after.uid() != 0
            || !after.is_symlink()
            || (before.dev(), before.ino()) != (after.dev(), after.ino())
        {
            return Err(super::changed(&alias));
        }
        return Ok(expected.join(rest).into());
    }
    Ok(path.into())
}

pub(super) fn child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?.into())
}

pub(super) fn make_child_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    Ok(mkdirat(parent, name, Mode::from_raw_mode(0o777))?)
}

pub(super) fn read_file(parent: &File, name: &OsStr) -> io::Result<File> {
    checked_file(parent, name, OFlags::RDONLY)
}

pub(super) fn require_writable(parent: &File, name: &OsStr, expected: &File) -> io::Result<()> {
    let writable = checked_file(parent, name, OFlags::WRONLY)?;
    if id(&writable)? != id(expected)? {
        return Err(io::Error::other("file changed before write admission"));
    }
    Ok(())
}

fn checked_file(parent: &File, name: &OsStr, access: OFlags) -> io::Result<File> {
    let expected = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(expected.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let file = File::from(openat(parent, name, access | REGULAR, Mode::empty())?);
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

pub(super) fn create_file(parent: &File, name: &OsStr, mode: RawMode) -> io::Result<File> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(openat(parent, name, flags, Mode::from_raw_mode(mode))?.into())
}

pub(super) fn names(parent: &File) -> io::Result<Vec<OsString>> {
    let names = rustix::fs::Dir::read_from(parent)?
        .map(|entry| entry.map(|entry| OsStr::from_bytes(entry.file_name().to_bytes()).to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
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
