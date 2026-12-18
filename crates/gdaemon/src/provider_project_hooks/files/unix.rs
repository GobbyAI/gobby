use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};

use super::Kind;

pub(super) struct Held(File);

const READ_DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl Held {
    pub(super) fn root(path: &Path) -> io::Result<Self> {
        let mut directory = Self(File::from(fs::open("/", READ_DIR, Mode::empty())?));
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => directory = directory.child(name)?,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid project root",
                    ));
                }
            }
        }
        Ok(directory)
    }

    pub(super) fn duplicate(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub(super) fn child(&self, name: &OsStr) -> io::Result<Self> {
        Ok(Self(File::from(fs::openat(
            &self.0,
            name,
            READ_DIR,
            Mode::empty(),
        )?)))
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o777)).map_err(Into::into)
    }

    pub(super) fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        let stat = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Link,
            FileType::RegularFile => Kind::File,
            _ => Kind::Other,
        })
    }

    pub(super) fn open_file(&self, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        Ok(File::from(fs::openat(&self.0, name, flags, Mode::empty())?))
    }

    pub(super) fn open_append(&self, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDWR
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        Ok(File::from(fs::openat(
            &self.0,
            name,
            flags,
            Mode::from_raw_mode(0o666),
        )?))
    }

    pub(super) fn symlink(&self, target: &Path, name: &OsStr) -> io::Result<()> {
        fs::symlinkat(target, &self.0, name).map_err(Into::into)
    }

    pub(super) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let text = fs::readlinkat(&self.0, name, Vec::new())?;
        Ok(PathBuf::from(OsString::from_vec(text.into_bytes())))
    }

    pub(super) fn create_file(&self, name: &OsStr) -> io::Result<File> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(File::from(fs::openat(
            &self.0,
            name,
            flags,
            Mode::from_raw_mode(0o600),
        )?))
    }

    pub(super) fn rename(&self, source: &OsStr, destination: &OsStr) -> io::Result<()> {
        fs::renameat(&self.0, source, &self.0, destination).map_err(Into::into)
    }

    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        fs::unlinkat(&self.0, name, AtFlags::empty()).map_err(Into::into)
    }
}
