//! The Windows folder behind [`HeldFolder`](crate::files_home::held_folder::HeldFolder). Its
//! handles share deletion, so holding a folder never blocks a rename.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Write as _};
use std::os::windows::io::OwnedHandle;
use std::path::{Component, Path};

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};

use crate::windows_security::require_user_owner;

use super::super::held_folder::admit_replace_target;
use super::super::windows_grammar::split_root;
use super::super::{Admitted, FilesHomeError};
use super::nt::{self, DIRECTORY_ACCESS, SHARE_ALL};
use super::refuse_leaf;

#[derive(Debug)]
pub(in crate::files_home) struct Folder(OwnedHandle);

impl Folder {
    pub(in crate::files_home) fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err(FilesHomeError::InvalidPath);
        }
        let (prefix, names) =
            split_root(&nt::full_path(path)?).ok_or(FilesHomeError::InvalidPath)?;
        let mut folder = Self::admit(nt::open_prefix(&prefix)?)?;
        for name in &names {
            folder = folder.child(name)?;
        }
        Ok(folder)
    }

    pub(in crate::files_home) fn folder(&self, name: &OsStr) -> Result<Self, FilesHomeError> {
        self.child(&entry_name(name)?)
    }

    pub(in crate::files_home) fn open(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        let name = entry_name(name)?;
        let handle = nt::open_at(
            &self.0,
            &name,
            FILE_GENERIC_READ,
            SHARE_ALL,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        )
        .map_err(|error| refuse_leaf(&self.0, &name, error))?;
        let info = nt::info(&handle)?;
        if info.is_reparse() {
            return Err(FilesHomeError::Symlink);
        }
        if info.is_directory() {
            return Err(FilesHomeError::NotRegular);
        }
        if info.links > 1 {
            return Err(FilesHomeError::HardLinked);
        }
        Ok(File::from(handle))
    }

    pub(in crate::files_home) fn open_owned_admitted(
        &self,
        name: &OsStr,
    ) -> Result<Admitted<File>, FilesHomeError> {
        let file = self.open(name)?;
        require_user_owner(&file)?;
        let info = nt::info(&file)?;
        Ok(Admitted {
            inner: file,
            identity: info.identity,
            len: info.len,
        })
    }

    pub(in crate::files_home) fn same_directory(
        &self,
        other: &Self,
    ) -> Result<bool, FilesHomeError> {
        Ok(nt::info(&self.0)?.identity == nt::info(&other.0)?.identity)
    }

    pub(in crate::files_home) fn names(&self) -> Result<Vec<OsString>, FilesHomeError> {
        let mut listing = nt::Listing::open(&self.0)?;
        let mut names = Vec::new();
        while let Some(name) = listing.next_name()? {
            names.push(name);
        }
        Ok(names)
    }

    pub(in crate::files_home) fn create_folder(
        &self,
        name: &OsStr,
    ) -> Result<Self, FilesHomeError> {
        Self::admit(nt::open_at(
            &self.0,
            &entry_name(name)?,
            DIRECTORY_ACCESS,
            SHARE_ALL,
            FILE_OPEN_IF,
            FILE_DIRECTORY_FILE,
        )?)
    }

    /// The handle comes from the create itself, so it names the owner-only folder just made. It
    /// carries `DELETE` so the folder can later be removed through it.
    pub(in crate::files_home) fn create_private_folder(
        &self,
        name: &OsStr,
    ) -> Result<Self, FilesHomeError> {
        Self::admit(nt::create_private_folder_at(
            &self.0,
            &entry_name(name)?,
            DIRECTORY_ACCESS | DELETE,
        )?)
    }

    pub(in crate::files_home) fn create(&self, name: &OsStr) -> Result<File, FilesHomeError> {
        let created = nt::open_at(
            &self.0,
            &entry_name(name)?,
            FILE_GENERIC_WRITE,
            SHARE_ALL,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )?;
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
        let file = self.deletable(&from)?;
        Ok(nt::rename(&file, Some(&folder.0), &to, false)?)
    }

    pub(in crate::files_home) fn remove(&self, name: &OsStr) -> Result<(), FilesHomeError> {
        Ok(nt::delete(&self.deletable(&entry_name(name)?)?)?)
    }

    pub(in crate::files_home) fn rename_folder_new_into(
        &self,
        from: &OsStr,
        folder: &Self,
        to: &OsStr,
    ) -> Result<(), FilesHomeError> {
        let (from, to) = (entry_name(from)?, entry_name(to)?);
        let source = nt::open_at(
            &self.0,
            &from,
            DIRECTORY_ACCESS | DELETE,
            SHARE_ALL,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        let source = Self::admit(source)?;
        Ok(nt::rename(&source.0, Some(&folder.0), &to, false)?)
    }

    pub(in crate::files_home) fn replace_staged_file(
        &self,
        current_parent: &Self,
        staged: &OsStr,
        target: &OsStr,
    ) -> Result<(), FilesHomeError> {
        let (staged, target) = (entry_name(staged)?, entry_name(target)?);
        if nt::info(&self.0)?.identity != nt::info(&current_parent.0)?.identity {
            return Err(FilesHomeError::IdentityChanged);
        }
        let file = self.deletable(&staged)?;
        Ok(nt::rename(&file, Some(&self.0), &target, true)?)
    }

    pub(in crate::files_home) fn replace_file(
        &self,
        name: &OsStr,
        content: &[u8],
    ) -> Result<(), FilesHomeError> {
        let target = entry_name(name)?;
        admit_replace_target(self.open(name))?;
        let stage = format!(".workspace-{}.tmp", uuid::Uuid::new_v4().simple());
        let file = nt::open_at(
            &self.0,
            &entry_name(OsStr::new(&stage))?,
            FILE_GENERIC_WRITE | DELETE,
            0,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )?;
        let mut file = File::from(file);
        let published = (|| {
            file.write_all(content)?;
            file.sync_all()?;
            admit_replace_target(self.open(name))?;
            nt::rename(&file, Some(&self.0), &target, true)?;
            Ok::<(), FilesHomeError>(())
        })();
        if let Err(cause) = published {
            return match nt::delete(&file) {
                Ok(()) => Err(cause),
                Err(cleanup) => Err(FilesHomeError::StageCleanup {
                    cause: Box::new(cause),
                    cleanup: Box::new(cleanup.into()),
                }),
            };
        }
        self.sync()
    }

    pub(in crate::files_home) fn sync(&self) -> Result<(), FilesHomeError> {
        let directory = nt::open_at(
            &self.0,
            &[],
            FILE_ADD_FILE,
            SHARE_ALL,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(nt::flush(&directory)?)
    }

    /// Deletes `folder` through its own handle, never by name, so a swap can't redirect it. The
    /// deletion completes when its last handle closes.
    pub(in crate::files_home) fn remove_private_folder(
        &self,
        name: &OsStr,
        folder: &Self,
    ) -> Result<bool, FilesHomeError> {
        entry_name(name)?;
        nt::delete(&folder.0)?;
        Ok(true)
    }

    /// Opens the file `name` itself, never what it links to, with the access a rename or a
    /// removal needs.
    fn deletable(&self, name: &[u16]) -> io::Result<OwnedHandle> {
        nt::open_at(
            &self.0,
            name,
            DELETE,
            SHARE_ALL,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        )
    }

    fn child(&self, name: &[u16]) -> Result<Self, FilesHomeError> {
        Self::admit(nt::open_at(
            &self.0,
            name,
            DIRECTORY_ACCESS,
            SHARE_ALL,
            FILE_OPEN,
            0,
        )?)
    }

    /// Admits a handle opened without reparse processing when it is a plain directory.
    fn admit(handle: OwnedHandle) -> Result<Self, FilesHomeError> {
        let info = nt::info(&handle)?;
        if info.is_reparse() {
            return Err(FilesHomeError::Symlink);
        }
        if !info.is_directory() {
            return Err(io::Error::from(ErrorKind::NotADirectory).into());
        }
        Ok(Self(handle))
    }
}

fn entry_name(name: &OsStr) -> Result<Vec<u16>, FilesHomeError> {
    nt::entry_name(name).map_err(|_| FilesHomeError::InvalidPath)
}
