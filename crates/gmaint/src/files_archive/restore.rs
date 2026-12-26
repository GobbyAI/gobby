//! Restores an archived files home through directory handles that stay held.

use std::{
    io::{Read, Seek},
    path::Path,
};

use gobby_core::pid_file::MaintenanceAdmission;

use super::{FilesArchiveError, unbuilt};

/// Which members to restore, and the hash that the archive must have.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions<'a> {
    /// Directory in the archive that holds the files home. Empty for a hub backup.
    pub prefix: &'a str,
    pub expected_sha256: Option<&'a str>,
}

/// Restores `archive` into `files_home` while the caller holds the maintenance claim. Every
/// member is checked before the first write; files become 0600 and directories 0700.
pub fn restore_files_home(
    archive: impl Read + Seek,
    files_home: &Path,
    gobby_home: &Path,
    options: RestoreOptions<'_>,
    claim: &MaintenanceAdmission,
) -> Result<(), FilesArchiveError> {
    let _ = (archive, files_home, gobby_home, options, claim);
    Err(unbuilt())
}
