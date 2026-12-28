//! Descriptor-relative admission for private stdio logs and launch config files.

use std::ffi::OsStr;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, Write as _};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

use gobby_core::held_directory;
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, renameat, unlinkat};

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub(super) enum LaunchDirectory<'a> {
    Present(File),
    Absent { parent: File, name: &'a OsStr },
}

impl<'a> LaunchDirectory<'a> {
    /// Walk the named ancestry without resolving aliases or creating anything.
    pub(super) fn inspect(path: &'a Path) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(refused)?;
        let name = path.file_name().ok_or_else(refused)?;
        let mut components = parent.components();
        if components.next() != Some(Component::RootDir) {
            return Err(refused());
        }
        let mut directory = held_directory::open(Path::new("/"))?;
        check_ancestor(&directory)?;
        for part in components {
            let Component::Normal(name) = part else {
                return Err(refused());
            };
            directory = open_directory_at(&directory, name)?;
            check_ancestor(&directory)?;
        }

        match open_directory_at(&directory, name) {
            Ok(child) => {
                check_directory(&child)?;
                Ok(Self::Present(child))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An allow entry on the parent could be inherited by a new directory.
                check_private_acl(&directory)?;
                Ok(Self::Absent {
                    parent: directory,
                    name,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn existing_file(&self, name: &OsStr, access: OFlags) -> io::Result<Option<File>> {
        match self {
            Self::Present(directory) => open_existing_file(directory, name, access),
            Self::Absent { .. } => Ok(None),
        }
    }

    pub(super) fn make_private(self) -> io::Result<File> {
        let directory = match self {
            Self::Present(directory) => directory,
            Self::Absent { parent, name } => {
                match mkdirat(&parent, name, Mode::RWXU) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                open_directory_at(&parent, name)?
            }
        };
        check_directory(&directory)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            directory.set_permissions(Permissions::from_mode(0o700))?;
        }
        Ok(directory)
    }
}

fn open_directory_at(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(parent, name, DIRECTORY_FLAGS, Mode::empty())?.into())
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no arguments or memory effects.
    unsafe { libc::geteuid() }
}

fn check_ancestor(directory: &File) -> io::Result<()> {
    let status = directory.metadata()?;
    if (status.uid() != 0 && status.uid() != effective_uid())
        || (status.mode() & 0o022 != 0 && status.mode() & 0o1000 == 0)
    {
        return Err(refused());
    }
    #[cfg(target_os = "macos")]
    if held_directory::acl_allows_write(directory.as_fd())? {
        return Err(refused());
    }
    Ok(())
}

fn check_directory(directory: &File) -> io::Result<()> {
    let status = directory.metadata()?;
    if status.uid() != effective_uid() || status.mode() & 0o022 != 0 {
        return Err(refused());
    }
    check_private_acl(directory)
}

fn check_private_acl(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if held_directory::acl_allows_access(file.as_fd())? {
        return Err(refused());
    }
    #[cfg(not(target_os = "macos"))]
    let _ = file;
    Ok(())
}

fn check_file(file: &File) -> io::Result<Metadata> {
    let status = file.metadata()?;
    if !status.is_file() || status.uid() != effective_uid() || status.nlink() != 1 {
        return Err(refused());
    }
    check_private_acl(file)?;
    Ok(status)
}

fn open_existing_file(directory: &File, name: &OsStr, access: OFlags) -> io::Result<Option<File>> {
    match openat(directory, name, access | FILE_FLAGS, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            check_file(&file)?;
            Ok(Some(file))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Write a new, private inode and publish it only after validation and sync.
pub(super) fn publish_private_file(
    directory: &File,
    name: &OsStr,
    contents: &[u8],
) -> io::Result<File> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let temporary = format!(
        ".stdio-launch-{}-{}",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    );
    let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::EXCL | FILE_FLAGS;
    let mut file = File::from(openat(
        directory,
        temporary.as_str(),
        flags,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| {
        if check_file(&file)?.mode() & 0o077 != 0 {
            return Err(refused());
        }
        file.write_all(contents)?;
        file.sync_all()?;
        renameat(directory, temporary.as_str(), directory, name)?;
        Ok(file)
    })();
    if result.is_err() {
        let _ = unlinkat(directory, temporary.as_str(), AtFlags::empty());
    }
    result
}

fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}
