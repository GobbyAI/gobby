//! The Unix folder behind [`HeldFolder`](crate::files_home::held_folder::HeldFolder).

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path};

use super::super::sys::{self, DIRECTORY_FLAGS, TEMP_FLAGS};
use super::super::{FilesHomeError, Hooks};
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
        let (held, _) = super::hold(path, false, false, &Hooks::default())?;
        Ok(Self(held.root))
    }

    pub(in crate::files_home) fn folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.directory(&entry_name(name)?).map(Self)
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
        let (from, to) = (entry_name(from)?, entry_name(to)?);
        let directory = self.0.as_raw_fd();
        Ok(sys::rename_no_replace(directory, &from, directory, &to)?)
    }

    pub(in crate::files_home) fn remove(&self, name: &OsStr) -> Result<(), FilesHomeError> {
        Ok(sys::unlink_at(self.0.as_raw_fd(), &entry_name(name)?, 0)?)
    }

    fn directory(&self, name: &CStr) -> Result<OwnedFd, FilesHomeError> {
        let directory = self.0.as_raw_fd();
        sys::open_at(directory, name, DIRECTORY_FLAGS, 0)
            .map_err(|error| refuse_component(directory, name, error))
    }
}

/// One literal entry name: no separator, NUL, `.` or `..`.
fn entry_name(name: &OsStr) -> Result<CString, FilesHomeError> {
    let bytes = name.as_bytes();
    if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
        return Err(FilesHomeError::InvalidPath);
    }
    sys::c_name(bytes).map_err(|_| FilesHomeError::InvalidPath)
}
