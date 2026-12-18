//! A folder held open by descriptor or handle.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::Path;

use super::FilesHomeError;
#[cfg(unix)]
use super::unix::held::Folder;
#[cfg(windows)]
use super::windows::held::Folder;

/// A folder held open, so every read and write below it starts from the folder itself.
///
/// Use [`Self::hold_private`] when the folder needs the private ownership and mode
/// checks of [`super::FilesHome`].
#[derive(Debug)]
pub struct HeldFolder(Folder);

impl HeldFolder {
    /// Holds the folder at `path`, an absolute path that names no link.
    pub fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        Folder::hold(path).map(Self)
    }

    /// Holds an existing owner-only folder below trusted ancestors on Unix.
    ///
    /// Uses the private files-home policy and creates no capture directory.
    /// Other platforms return [`FilesHomeError::Unsupported`] before accessing `path`.
    pub fn hold_private(path: &Path) -> Result<Self, FilesHomeError> {
        #[cfg(unix)]
        {
            Folder::hold_private(path).map(Self)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(FilesHomeError::Unsupported)
        }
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
    pub fn create_folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.0.create_folder(name).map(Self)
    }

    /// Creates and holds the new folder `name` in this folder, private to its owner from its
    /// creation. A taken name is refused, and so is a folder that proves not to be private.
    pub fn create_private_folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.0.create_private_folder(name).map(Self)
    }

    /// Creates the private file `name` in this folder. A taken name is refused.
    pub fn create(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        self.0.create(name)
    }

    /// Renames `from` to `to` in this folder. A taken name is refused.
    pub fn rename_new(&self, from: &OsStr, to: &OsStr) -> Result<(), FilesHomeError> {
        self.0.rename_new(from, to)
    }

    /// Moves the file `from` in this folder to `to` in `folder`, which must be on the same
    /// file system. A taken name is refused.
    pub fn rename_new_into(
        &self,
        from: &OsStr,
        folder: &Self,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        self.0.rename_new_into(from, &folder.0, to)
    }

    /// Removes the file `name` from this folder.
    pub fn remove(&self, name: &OsStr) -> Result<(), FilesHomeError> {
        self.0.remove(name)
    }

    /// Removes the empty private folder `name` in this folder, held as `folder`, without ever
    /// reaching another folder swapped in under that name. A folder with entries is refused.
    /// Windows deletes through `folder`'s own handle. Unix removes by name only when this folder
    /// lets no other principal rename its entries, and otherwise leaves it: `Ok(false)`.
    pub fn remove_private_folder(
        &self,
        name: &OsStr,
        folder: &Self,
    ) -> Result<bool, FilesHomeError> {
        self.0.remove_private_folder(name, &folder.0)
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

    fn create_folder(&self, _name: &OsStr) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn create(&self, _name: &OsStr) -> Result<File, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn rename_new(&self, _from: &OsStr, _to: &OsStr) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn remove(&self, _name: &OsStr) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn create_private_folder(&self, _name: &OsStr) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn rename_new_into(
        &self,
        _from: &OsStr,
        _folder: &Self,
        _to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn remove_private_folder(&self, _name: &OsStr, _folder: &Self) -> Result<bool, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests;
