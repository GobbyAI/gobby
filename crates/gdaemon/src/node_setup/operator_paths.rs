//! Held operator directories for node enrollment and service setup.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use gobby_core::{durable_file::FileLock, held_directory};
use rustix::fs::{
    AtFlags, FlockOperation, Mode, OFlags, flock, mkdirat, openat, renameat, unlinkat,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use rustix::fs::{RenameFlags, renameat_with};
use rustix::io::Errno;

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

/// Resolve the supplied home once. Subsequent traversal refuses links below it.
pub fn resolve_home(home: &Path) -> io::Result<PathBuf> {
    let resolved = fs::canonicalize(home)?;
    walk(&resolved, false)?.verify()?;
    Ok(resolved)
}

/// Resolve an explicit absolute home and privately create its missing suffix.
/// Resolve aliases in the existing prefix before walking the suffix without links.
pub fn resolve_or_create_home(home: &Path) -> io::Result<PathBuf> {
    if !home.is_absolute()
        || home.file_name().is_none()
        || home
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(refused(home));
    }

    let mut existing = home;
    let mut suffix = Vec::new();
    let mut resolved = loop {
        match fs::canonicalize(existing) {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some((parent, name)) = existing.parent().zip(existing.file_name()) else {
                    return Err(error);
                };
                suffix.push(name);
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    };
    resolved.extend(suffix.into_iter().rev());
    OperatorDirectory::create(&resolved)?;
    Ok(resolved)
}

/// An operator-owned directory held across a read or atomic publication.
#[derive(Debug)]
pub struct OperatorDirectory {
    path: PathBuf,
    file: File,
    uid: u32,
}

impl OperatorDirectory {
    /// Open an existing resolved directory without following links.
    pub fn open(path: &Path) -> io::Result<Self> {
        walk(path, false)
    }

    /// Create missing directories beneath trusted ancestors without following links.
    pub fn create(path: &Path) -> io::Result<Self> {
        walk(path, true)
    }

    /// Check that the validated path still names this directory.
    pub fn verify(&self) -> io::Result<()> {
        check_directory(&self.file, &self.path, self.uid, true)?;
        if !held_directory::still_names(&self.path, &self.file) {
            return Err(refused(&self.path));
        }
        Ok(())
    }

    /// Open a regular, single-link file belonging to the operator, if it exists.
    /// Set `private` for files carrying credentials or other private values.
    pub fn open_file(&self, name: &OsStr, private: bool) -> io::Result<Option<File>> {
        self.verify()?;
        check_name(name)?;
        match openat(&self.file, name, OFlags::RDONLY | FILE_FLAGS, Mode::empty()) {
            Ok(fd) => {
                let file = File::from(fd);
                check_file(&file, &self.path.join(name), self.uid, private)?;
                Ok(Some(file))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Atomically publish a service file (0644) or private file (0600).
    pub fn replace(&self, name: &OsStr, contents: &[u8], mode: u32) -> io::Result<()> {
        self.open_file(name, mode == 0o600)?;
        self.publish(name, contents, mode, |directory, stage, name| {
            renameat(directory, stage, directory, name)
        })
    }

    /// Publish a new file, preserving any existing entry at that name.
    /// After a sync error, the caller must check whether publication occurred.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn create_file(&self, name: &OsStr, contents: &[u8], mode: u32) -> io::Result<()> {
        self.publish(name, contents, mode, |directory, stage, name| {
            renameat_with(directory, stage, directory, name, RenameFlags::NOREPLACE)
        })
    }

    /// Remove and sync a private file under the caller's enrollment lock.
    pub fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        if self.open_file(name, true)?.is_some() {
            unlinkat(&self.file, name, AtFlags::empty())?;
        }
        // A retry may see a name removed by an earlier, unsynced attempt.
        self.sync()
    }

    /// Sync the held directory before settling an ambiguous publication.
    pub fn sync(&self) -> io::Result<()> {
        self.verify()?;
        self.file.sync_all()?;
        self.verify()
    }

    /// Take an exclusive advisory lock on a private regular file.
    pub fn lock(&self, name: &OsStr) -> io::Result<FileLock> {
        self.verify()?;
        check_name(name)?;
        let flags = OFlags::RDWR | OFlags::CREATE | FILE_FLAGS;
        let file = File::from(openat(&self.file, name, flags, Mode::RUSR | Mode::WUSR)?);
        check_file(&file, &self.path.join(name), self.uid, true)?;
        let lock = loop {
            match flock(&file, FlockOperation::LockExclusive) {
                Ok(()) => break FileLock::from_locked(file),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let named = self
            .open_file(name, true)?
            .ok_or_else(|| refused(&self.path.join(name)))?;
        let named = named.metadata()?;
        let locked = lock.file().metadata()?;
        if (named.dev(), named.ino()) != (locked.dev(), locked.ino()) {
            return Err(refused(&self.path.join(name)));
        }
        Ok(lock)
    }

    fn publish(
        &self,
        name: &OsStr,
        contents: &[u8],
        mode: u32,
        rename: impl FnOnce(&File, &OsStr, &OsStr) -> Result<(), Errno>,
    ) -> io::Result<()> {
        self.verify()?;
        check_name(name)?;
        if !matches!(mode, 0o600 | 0o644) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let private = mode == 0o600;
        let temporary = format!(".node-setup-{}.tmp", uuid::Uuid::new_v4().simple());
        let stage = OsStr::new(&temporary);
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | FILE_FLAGS;
        let mut file = File::from(openat(&self.file, stage, flags, Mode::RUSR | Mode::WUSR)?);
        let published = (|| {
            file.set_permissions(Permissions::from_mode(mode))?;
            check_file(&file, &self.path.join(stage), self.uid, private)?;
            file.write_all(contents)?;
            file.sync_all()?;
            self.verify()?;
            rename(&self.file, stage, name)?;
            self.sync()
        })();
        if published.is_err() {
            let _ = unlinkat(&self.file, stage, AtFlags::empty());
        }
        published
    }
}

fn walk(path: &Path, create: bool) -> io::Result<OperatorDirectory> {
    let components = path
        .strip_prefix("/")
        .map_err(|_| refused(path))?
        .components();
    if components.clone().next().is_none()
        || components
            .clone()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(refused(path));
    }
    // SAFETY: geteuid takes no arguments and reads the process credentials.
    let uid = unsafe { libc::geteuid() };
    let mut current_path = PathBuf::from("/");
    let mut file = held_directory::open(&current_path)?;
    check_directory(&file, &current_path, uid, false)?;
    for component in components {
        let name = component.as_os_str();
        current_path.push(name);
        let next = match openat(&file, name, DIRECTORY_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&file, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                openat(&file, name, DIRECTORY_FLAGS, Mode::empty())?
            }
            Ok(fd) => fd,
            Err(Errno::LOOP | Errno::NOTDIR) => return Err(refused(&current_path)),
            Err(error) => return Err(error.into()),
        };
        file = File::from(next);
        check_directory(&file, &current_path, uid, current_path.as_path() == path)?;
    }
    let directory = OperatorDirectory {
        path: path.to_path_buf(),
        file,
        uid,
    };
    directory.verify()?;
    Ok(directory)
}

fn check_directory(file: &File, path: &Path, uid: u32, final_directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    let owner = metadata.uid();
    let mode = metadata.mode();
    let writable_by_others = mode & 0o022 != 0;
    if !metadata.is_dir()
        || (owner != 0 && owner != uid)
        || (writable_by_others && mode & 0o1000 == 0)
        || (final_directory && (owner != uid || writable_by_others))
    {
        return Err(refused(path));
    }
    #[cfg(target_os = "macos")]
    if held_directory::acl_allows_write(file.as_fd())? {
        return Err(refused(path));
    }
    Ok(())
}

fn check_file(file: &File, path: &Path, uid: u32, private: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    let disallowed_mode = if private { 0o077 } else { 0o022 };
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.mode() & disallowed_mode != 0
    {
        return Err(refused(path));
    }
    #[cfg(target_os = "macos")]
    {
        let untrusted_access = if private {
            held_directory::acl_allows_access(file.as_fd())?
        } else {
            held_directory::acl_allows_write(file.as_fd())?
        };
        if untrusted_access {
            return Err(refused(path));
        }
    }
    Ok(())
}

fn check_name(name: &OsStr) -> io::Result<()> {
    if Path::new(name).file_name() != Some(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn refused(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "node setup path is not a protected operator path: {}",
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests;
