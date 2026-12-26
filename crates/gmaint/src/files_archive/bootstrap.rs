//! Adopts an archived bootstrap.yaml while the destination keeps what it owns.

use std::path::Path;

use serde_yaml::Mapping;

use super::{FilesArchiveError, unbuilt};

/// The archived bootstrap with the destination's `files_home`, `database_url` and pending
/// `credential_rotation`. The API key pair survives only with `restore_identity`.
pub fn archived_bootstrap(
    destination: &Mapping,
    archived: &[u8],
    files_home: &Path,
    restore_identity: bool,
) -> Result<Mapping, FilesArchiveError> {
    let _ = (destination, archived, files_home, restore_identity);
    Err(unbuilt())
}

/// Refuses to restore an API key unless the archive names the machine it is bound to.
pub fn require_archived_machine_id(archived: Option<&[u8]>) -> Result<(), FilesArchiveError> {
    let _ = archived;
    Err(unbuilt())
}
