//! Writes the files home into a private archive.

use std::{fs::File, path::Path};

use super::{FilesArchiveError, unbuilt};

/// What an archive holds, for the backup manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSummary {
    pub members: usize,
    pub sha256: String,
    pub size_bytes: u64,
}

/// An archive that is still being written, in a private directory beside its final name.
/// Dropping it unpublished removes both.
#[derive(Debug)]
pub struct StagedArchive {
    file: File,
}

impl StagedArchive {
    /// Creates the staging directory 0700 and the archive in it 0600.
    pub fn create(output: &Path) -> Result<Self, FilesArchiveError> {
        let _ = output;
        Err(unbuilt())
    }

    pub fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// Syncs the archive and moves it to its final name.
    pub fn publish(self) -> Result<(), FilesArchiveError> {
        Err(unbuilt())
    }
}

/// Archives `files_home` into `output`. Every refusal comes before any file is opened.
pub fn archive_files_home(
    files_home: &Path,
    gobby_home: &Path,
    output: &Path,
) -> Result<ArchiveSummary, FilesArchiveError> {
    let _ = (files_home, gobby_home, output);
    Err(unbuilt())
}
