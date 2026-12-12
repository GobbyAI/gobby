//! A read-only folder held open by descriptor or handle.
//!
//! Interface only: every read answers [`FilesHomeError::Unsupported`].

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::Path;

use super::FilesHomeError;

/// A folder held open, so every read below it starts from the folder itself.
///
/// Unlike [`super::FilesHome`] it takes a folder of any owner or mode and creates nothing.
#[derive(Debug)]
pub struct HeldFolder;

impl HeldFolder {
    /// Holds the folder at `path`, an absolute path that names no link.
    pub fn hold(_path: &Path) -> Result<Self, FilesHomeError> {
        Ok(Self)
    }

    /// Holds the folder `name` in this folder.
    pub fn folder(&self, _name: &OsStr) -> Result<Self, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    /// Opens `name` in this folder for reading: a regular file with one link. Each call is a
    /// new open with its own offset.
    pub fn open(&self, _name: &OsStr) -> Result<File, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    /// The names in this folder, in no particular order.
    pub fn names(&self) -> Result<Vec<OsString>, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests;
