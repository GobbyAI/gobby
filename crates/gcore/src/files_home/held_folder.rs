//! A read-only folder held open by descriptor or handle.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::Path;

use super::FilesHomeError;
#[cfg(unix)]
use super::unix::held::Folder;
#[cfg(windows)]
use super::windows::held::Folder;

/// A folder held open, so every read below it starts from the folder itself.
///
/// Unlike [`super::FilesHome`] it takes a folder of any owner or mode and creates nothing.
#[derive(Debug)]
pub struct HeldFolder(Folder);

impl HeldFolder {
    /// Holds the folder at `path`, an absolute path that names no link.
    pub fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        Folder::hold(path).map(Self)
    }

    /// Holds the folder `name` in this folder.
    pub fn folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.0.folder(name).map(Self)
    }

    /// Opens `name` in this folder for reading: a regular file with one link. Each call is a
    /// new open with its own offset.
    pub fn open(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        self.0.open(name)
    }

    /// The names in this folder, in no particular order.
    pub fn names(&self) -> Result<Vec<OsString>, FilesHomeError> {
        self.0.names()
    }

    /// Holds the folder `name` in this folder, creating it when it is absent.
    pub fn create_folder(&self, _name: &OsStr) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    /// Creates the private file `name` in this folder. A taken name is refused.
    pub fn create(&self, _name: &OsStr) -> Result<File, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    /// Renames `from` to `to` in this folder. A taken name is refused.
    pub fn rename_new(&self, _from: &OsStr, _to: &OsStr) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    /// Removes the file `name` from this folder.
    pub fn remove(&self, _name: &OsStr) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}

#[cfg(not(any(unix, windows)))]
#[derive(Debug)]
struct Folder;

#[cfg(not(any(unix, windows)))]
impl Folder {
    fn hold(_path: &Path) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn folder(&self, _name: &OsStr) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn open(&self, _name: &OsStr) -> Result<File, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn names(&self) -> Result<Vec<OsString>, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests;
