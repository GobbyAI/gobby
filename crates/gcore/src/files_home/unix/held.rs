//! The Unix folder behind [`HeldFolder`](crate::files_home::held_folder::HeldFolder).

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path};

use super::super::held_folder::admit_replace_target;
use super::super::sys::{self, DIRECTORY_FLAGS, TEMP_FLAGS};
use super::super::{Admitted, FilesHomeError, Hooks, Untrusted};
use super::{refuse_component, refuse_leaf};

#[derive(Debug)]
pub(in crate::files_home) struct Folder(OwnedFd);

impl Folder {
    pub(in crate::files_home) fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        let mut components = path.components();
        if components.next() != Some(Component::RootDir) {
            return Err(FilesHomeError::InvalidPath);
        }
        let mut folder = Self(sys::open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS, 0)?);
        for component in components {
            folder = folder.folder(component.as_os_str())?;
        }
        Ok(folder)
    }

    pub(in crate::files_home) fn hold_private(path: &Path) -> Result<Self, FilesHomeError> {
        let (held, _) = super::hold(path, false, super::Admission::Private, &Hooks::default())?;
        Ok(Self(held.root))
    }

    pub(in crate::files_home) fn folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.directory(&entry_name(name)?).map(Self)
    }

    pub(in crate::files_home) fn checked_folder(
        &self,
        name: &OsStr,
        refused_mode: libc::mode_t,
    ) -> Result<Self, FilesHomeError> {
        let folder = self.folder(name)?;
        let status = sys::fstat(folder.0.as_fd())?;
        check_owned(folder.0.as_fd(), &status, refused_mode)?;
        Ok(folder)
    }

    pub(in crate::files_home) fn open(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        let name = entry_name(name)?;
        let directory = self.0.as_raw_fd();
        // A FIFO opened without O_NONBLOCK waits for a writer; the check below refuses it.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let opened = sys::open_at(directory, &name, flags, 0)
            .map_err(|error| refuse_leaf(directory, &name, error))?;
        let status = sys::fstat(opened.as_fd())?;
        if sys::kind(&status) != libc::S_IFREG {
            return Err(FilesHomeError::NotRegular);
        }
        if status.st_nlink > 1 {
            return Err(FilesHomeError::HardLinked);
        }
        Ok(File::from(opened))
    }

    pub(in crate::files_home) fn open_owned(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        let file = self.open(name)?;
        let status = sys::fstat(file.as_fd())?;
        if status.st_nlink != 1 {
            return Err(FilesHomeError::HardLinked);
        }
        check_owned(file.as_fd(), &status, 0o022)?;
        Ok(file)
    }

    pub(in crate::files_home) fn open_owned_admitted(
        &self,
        name: &OsStr,
    ) -> Result<Admitted<File>, FilesHomeError> {
        let file = self.open_owned(name)?;
        let status = sys::fstat(file.as_fd())?;
        Ok(Admitted {
            inner: file,
            identity: sys::identity(&status),
            len: status.st_size.max(0) as u64,
        })
    }

    pub(in crate::files_home) fn same_directory(
        &self,
        other: &Self,
    ) -> Result<bool, FilesHomeError> {
        let own = sys::fstat(self.0.as_fd())?;
        let other = sys::fstat(other.0.as_fd())?;
        Ok(sys::identity(&own) == sys::identity(&other))
    }

    pub(in crate::files_home) fn names(&self) -> Result<Vec<OsString>, FilesHomeError> {
        // A duplicate descriptor would share this one's read position, so list a fresh open.
        let mut stream = sys::DirectoryStream::open(self.directory(c".")?)?;
        let mut names = Vec::new();
        while let Some(name) = stream.next_name()? {
            names.push(name);
        }
        Ok(names)
    }

    pub(in crate::files_home) fn create_folder(
        &self,
        name: &OsStr,
    ) -> Result<Self, FilesHomeError> {
        let name = entry_name(name)?;
        match sys::mkdir_at_mode(self.0.as_raw_fd(), &name, 0o777) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error.into()),
            _ => self.directory(&name).map(Self),
        }
    }

    /// Makes the folder with mode 0700, then proves on the opened descriptor that it is owned by
    /// the effective uid with no group or other bits, so a swap after the mkdir is refused. On
    /// macOS an inherited extended ACL, which could grant others access, is refused too.
    pub(in crate::files_home) fn create_private_folder(
        &self,
        name: &OsStr,
    ) -> Result<Self, FilesHomeError> {
        let name = entry_name(name)?;
        sys::mkdir_at_mode(self.0.as_raw_fd(), &name, 0o700)?;
        let folder = self.directory(&name)?;
        let status = sys::fstat(folder.as_fd())?;
        if status.st_uid != super::effective_uid() {
            return Err(FilesHomeError::Untrusted(Untrusted::RootOwner));
        }
        if status.st_mode & 0o077 != 0 {
            return Err(FilesHomeError::Untrusted(Untrusted::RootMode));
        }
        #[cfg(target_os = "macos")]
        if sys::has_extended_acl(folder.as_fd())? {
            // The folder is ours and empty; it goes only through the identity-checked cleanup.
            let _ = self.remove_if_held(&name, &folder);
            return Err(FilesHomeError::Untrusted(Untrusted::RootMode));
        }
        Ok(Self(folder))
    }

    pub(in crate::files_home) fn create(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        let name = entry_name(name)?;
        let created = sys::open_at(self.0.as_raw_fd(), &name, TEMP_FLAGS, 0o600)?;
        Ok(File::from(created))
    }

    pub(in crate::files_home) fn rename_new(
        &self,
        from: &OsStr,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        self.rename_new_into(from, self, to)
    }

    pub(in crate::files_home) fn rename_new_into(
        &self,
        from: &OsStr,
        folder: &Self,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        let (from, to) = (entry_name(from)?, entry_name(to)?);
        Ok(sys::rename_no_replace(
            self.0.as_raw_fd(),
            &from,
            folder.0.as_raw_fd(),
            &to,
        )?)
    }

    pub(in crate::files_home) fn remove(&self, name: &OsStr) -> Result<(), FilesHomeError> {
        Ok(sys::unlink_at(self.0.as_raw_fd(), &entry_name(name)?, 0)?)
    }

    pub(in crate::files_home) fn rename_folder_new_into(
        &self,
        from: &OsStr,
        folder: &Self,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        let source = self.folder(from)?;
        self.rename_new_into(from, folder, to)?;
        let moved = folder.folder(to)?;
        if sys::identity(&sys::fstat(source.0.as_fd())?)
            != sys::identity(&sys::fstat(moved.0.as_fd())?)
        {
            return Err(FilesHomeError::IdentityChanged);
        }
        Ok(())
    }

    pub(in crate::files_home) fn replace_file(
        &self,
        name: &OsStr,
        content: &[u8],
    ) -> Result<(), FilesHomeError> {
        let target = entry_name(name)?;
        admit_replace_target(self.open(name))?;
        let temporary = format!(".workspace-{}.tmp", uuid::Uuid::new_v4().simple());
        let stage = OsStr::new(&temporary);
        let stage_name = entry_name(stage)?;
        let fd = self.0.as_raw_fd();
        let mut file = self.create(stage)?;
        let identity = sys::identity(&sys::fstat(file.as_fd())?);
        let still_staged = || {
            let named = self.open(stage)?;
            Ok::<bool, FilesHomeError>(sys::identity(&sys::fstat(named.as_fd())?) == identity)
        };
        let published = (|| {
            file.write_all(content)?;
            file.sync_all()?;
            admit_replace_target(self.open(name))?;
            if !still_staged()? {
                return Err(FilesHomeError::IdentityChanged);
            }
            // A rename replaces the entry itself, so it never writes through a swapped link.
            sys::rename_at(fd, &stage_name, fd, &target)?;
            Ok::<(), FilesHomeError>(())
        })();
        if let Err(cause) = published {
            if !still_staged().unwrap_or(false) {
                return Err(cause);
            }
            return match self.remove(stage) {
                Ok(()) => Err(cause),
                Err(cleanup) => Err(FilesHomeError::StageCleanup {
                    cause: Box::new(cause),
                    cleanup: Box::new(cleanup),
                }),
            };
        }
        self.sync()?;
        let named = self.open(name)?;
        if sys::identity(&sys::fstat(named.as_fd())?) != identity {
            return Err(FilesHomeError::Replaced);
        }
        Ok(())
    }

    pub(in crate::files_home) fn replace_staged_file(
        &self,
        current_parent: &Self,
        staged: &OsStr,
        target: &OsStr,
    ) -> Result<(), FilesHomeError> {
        let (staged, target) = (entry_name(staged)?, entry_name(target)?);
        let expected = sys::identity(&sys::fstat(self.0.as_fd())?);
        let current = sys::identity(&sys::fstat(current_parent.0.as_fd())?);
        if current != expected {
            return Err(FilesHomeError::IdentityChanged);
        }
        let fd = self.0.as_raw_fd();
        Ok(sys::rename_at(fd, &staged, fd, &target)?)
    }

    pub(in crate::files_home) fn sync(&self) -> Result<(), FilesHomeError> {
        Ok(sys::sync_directory(&self.0)?)
    }

    /// Unix has no descriptor-bound rmdir, so `name` is removed only where no other principal
    /// can rename entries now and the entry at `name` is still `folder` itself; otherwise it
    /// stays.
    pub(in crate::files_home) fn remove_private_folder(
        &self,
        name: &OsStr,
        folder: &Self,
    ) -> Result<bool, FilesHomeError> {
        self.remove_if_held(&entry_name(name)?, &folder.0)
    }

    /// Removes the empty folder `name` when this folder is swap-proof and the entry at `name`,
    /// read without following links, has `held`'s device and inode. A miss leaves it.
    fn remove_if_held(&self, name: &CStr, held: &OwnedFd) -> Result<bool, FilesHomeError> {
        if !self.swap_proof()? {
            return Ok(false);
        }
        let held = sys::identity(&sys::fstat(held.as_fd())?);
        match sys::stat_at(self.0.as_raw_fd(), name) {
            Ok(entry) if sys::identity(&entry) == held => {}
            _ => return Ok(false),
        }
        sys::unlink_at(self.0.as_raw_fd(), name, libc::AT_REMOVEDIR)?;
        Ok(true)
    }

    /// Whether only the effective uid (or root) can rename entries here: the folder is the
    /// effective uid's with no group or other write, or it is sticky and owned by the effective
    /// uid or root. On macOS an extended ACL, which can grant renames, rules it out.
    fn swap_proof(&self) -> Result<bool, FilesHomeError> {
        let status = sys::fstat(self.0.as_fd())?;
        let euid = super::effective_uid();
        let private = status.st_uid == euid && status.st_mode & 0o022 == 0;
        let sticky =
            status.st_mode & libc::S_ISVTX != 0 && (status.st_uid == euid || status.st_uid == 0);
        #[cfg(target_os = "macos")]
        if sys::has_extended_acl(self.0.as_fd())? {
            return Ok(false);
        }
        Ok(private || sticky)
    }

    fn directory(&self, name: &CStr) -> Result<OwnedFd, FilesHomeError> {
        let directory = self.0.as_raw_fd();
        sys::open_at(directory, name, DIRECTORY_FLAGS, 0)
            .map_err(|error| refuse_component(directory, name, error))
    }
}

fn check_owned(
    fd: BorrowedFd<'_>,
    status: &libc::stat,
    refused_mode: libc::mode_t,
) -> Result<(), FilesHomeError> {
    if status.st_uid != super::effective_uid() {
        return Err(FilesHomeError::Untrusted(Untrusted::RootOwner));
    }
    if status.st_mode & refused_mode != 0 {
        return Err(FilesHomeError::Untrusted(Untrusted::RootMode));
    }
    #[cfg(target_os = "macos")]
    if sys::has_extended_acl(fd)? {
        return Err(FilesHomeError::Untrusted(Untrusted::RootMode));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
    Ok(())
}

/// One literal entry name: no separator, NUL, `.` or `..`.
fn entry_name(name: &OsStr) -> Result<CString, FilesHomeError> {
    let bytes = name.as_bytes();
    if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
        return Err(FilesHomeError::InvalidPath);
    }
    sys::c_name(bytes).map_err(|_| FilesHomeError::InvalidPath)
}
