//! Adopts an archived bootstrap.yaml while the destination keeps what it owns.

use std::path::Path;

use serde_yaml::{Mapping, Value};
use uuid::Uuid;

use super::FilesArchiveError;

/// The archived bootstrap with the destination's `files_home`, `database_url` and pending
/// `credential_rotation`. The API key pair survives only with `restore_identity`.
pub fn archived_bootstrap(
    destination: &Mapping,
    archived: &[u8],
    files_home: &Path,
    restore_identity: bool,
) -> Result<Mapping, FilesArchiveError> {
    // Parser errors quote the offending line, which can carry a credential.
    let loaded: Value =
        serde_yaml::from_slice(archived).map_err(|_| FilesArchiveError::Bootstrap)?;
    let mut data = match loaded {
        Value::Mapping(data) => data,
        _ => Mapping::new(),
    };
    for key in ["database_url", "credential_rotation"] {
        data.remove(key);
        if let Some(own) = destination.get(key) {
            data.insert(key.into(), own.clone());
        }
    }
    if !restore_identity {
        for key in ["api_key", "api_key_id"] {
            data.remove(key);
        }
    }
    let files_home = files_home.to_str().ok_or(FilesArchiveError::Bootstrap)?;
    data.insert("files_home".into(), files_home.into());
    if !data.contains_key("datastore_mode") {
        data.insert("datastore_mode".into(), "local".into());
    }
    Ok(data)
}

/// Refuses to restore an API key unless the archive names the machine it is bound to.
pub fn require_archived_machine_id(archived: Option<&[u8]>) -> Result<(), FilesArchiveError> {
    archived
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| Uuid::parse_str(text.trim()).ok())
        .map(drop)
        .ok_or(FilesArchiveError::MachineId)
}
