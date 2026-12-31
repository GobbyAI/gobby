//! A folder held open by descriptor or handle.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;

#[cfg(unix)]
use super::unix::held::Folder;
#[cfg(windows)]
use super::windows::held::Folder;
use super::{Admitted, Durability, FilesHomeError};

/// A folder held open, so every read and write below it starts from the folder itself.
///
/// Use [`Self::hold_private`] when the folder needs the private ownership and mode
/// checks of [`super::FilesHome`].
#[derive(Debug)]
pub struct HeldFolder(Folder);

/// A newly created owner-only staging directory held by descriptor.
#[derive(Debug)]
pub struct PrivateHeldFolder(HeldFolder);

impl Deref for PrivateHeldFolder {
    type Target = HeldFolder;

    fn deref(&self) -> &HeldFolder {
        &self.0
    }
}

/// The recovery state of a failed held-file edit.
#[derive(Debug, thiserror::Error)]
pub enum HeldEditError {
    /// No original entry was moved to the capture slot.
    #[error("file capture failed: {0}")]
    Capture(#[source] FilesHomeError),
    /// The captured entry was returned to the original name.
    #[error("file edit failed and the captured entry was restored: {cause}")]
    Restored {
        cause: FilesHomeError,
        durability: Durability,
    },
    /// The captured entry remains in the caller's private recovery slot.
    #[error("file edit failed: {cause}; the captured entry could not be restored: {restore}")]
    Parked {
        cause: FilesHomeError,
        restore: FilesHomeError,
    },
}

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

    /// Open an owned child directory without following symlinks, allowing only owner writes.
    #[cfg(unix)]
    pub fn owned_folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.0.checked_folder(name, 0o022).map(Self)
    }

    /// Open an owned child directory without following symlinks, allowing only owner access.
    #[cfg(unix)]
    pub fn private_folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.0.checked_folder(name, 0o077).map(Self)
    }

    /// Opens `name` in this folder for reading: a regular file with one link. Each call is a
    /// new open with its own offset.
    pub fn open(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        self.0.open(name)
    }

    /// Open an owned, single-link regular file without group or other write access.
    #[cfg(unix)]
    pub fn open_owned(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        self.0.open_owned(name)
    }

    /// Opens an owned regular file and returns the identity of the opened file.
    pub fn open_owned_admitted(&self, name: &OsStr) -> Result<Admitted<File>, FilesHomeError> {
        self.0.open_owned_admitted(name)
    }

    /// Compares the directory identities of two held descriptors.
    pub fn same_directory(&self, other: &Self) -> Result<bool, FilesHomeError> {
        self.0.same_directory(&other.0)
    }

    /// Reserves an owner-only directory for staging a held-file edit.
    pub fn create_edit_stage(&self, name: &OsStr) -> Result<PrivateHeldFolder, FilesHomeError> {
        self.create_private_folder(name).map(PrivateHeldFolder)
    }

    /// Captures the named entry and verifies its identity and contents before publishing a
    /// replacement. With no replacement, the verified original remains in the capture slot.
    /// Callers revalidate the current parent, serialize cooperating writers, stage durable
    /// replacement contents and retain the capture slot for recovery.
    pub fn edit_owned_file(
        &self,
        _name: &OsStr,
        _expected: &Admitted<File>,
        _capture: (&PrivateHeldFolder, &OsStr),
        _replacement: Option<(&PrivateHeldFolder, &OsStr)>,
        _verify: impl FnOnce(&File) -> io::Result<bool>,
    ) -> Result<Durability, HeldEditError> {
        Err(HeldEditError::Capture(FilesHomeError::Unsupported))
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

    /// Moves a child directory to an unused name in another held directory.
    /// The source must be a directory and cannot be a symlink or reparse point.
    pub fn rename_folder_new_into(
        &self,
        from: &OsStr,
        folder: &Self,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        self.0.rename_folder_new_into(from, &folder.0, to)
    }

    /// Publishes the complete bytes atomically at a regular file or unused name.
    /// Symlinks and non-regular targets are refused.
    pub fn replace_file(&self, name: &OsStr, content: &[u8]) -> Result<(), FilesHomeError> {
        self.0.replace_file(name, content)
    }

    /// Publish a file staged in this folder after confirming that the freshly opened
    /// destination parent is still this folder. The rename uses the original handle.
    pub fn replace_staged_file(
        &self,
        current_parent: &Self,
        staged: &OsStr,
        target: &OsStr,
    ) -> Result<(), FilesHomeError> {
        self.0
            .replace_staged_file(&current_parent.0, staged, target)
    }

    /// Flushes directory metadata through the held descriptor.
    pub fn sync(&self) -> Result<(), FilesHomeError> {
        self.0.sync()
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

    fn open_owned_admitted(&self, _name: &OsStr) -> Result<Admitted<File>, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn same_directory(&self, _other: &Self) -> Result<bool, FilesHomeError> {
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

    fn rename_folder_new_into(
        &self,
        _from: &OsStr,
        _folder: &Self,
        _to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn replace_file(&self, _name: &OsStr, _content: &[u8]) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn replace_staged_file(
        &self,
        _current_parent: &Self,
        _staged: &OsStr,
        _target: &OsStr,
    ) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    fn sync(&self) -> Result<(), FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}

#[cfg(any(unix, windows))]
pub(super) fn admit_replace_target(
    result: Result<File, FilesHomeError>,
) -> Result<(), FilesHomeError> {
    match result {
        Ok(_) => Ok(()),
        Err(FilesHomeError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests;
