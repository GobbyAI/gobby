//! `gobby sessions restore --all`, ported from `src/gobby/cli/sessions.py`: every archive in the
//! archive folder is restored to its session's recorded transcript path.
//!
//! The batch runs on the daemon for a machine the caller has already proven. Each archive name
//! ending in `.jsonl.gz` names an external id. That id's newest row on this machine gives the
//! destination, which must lie inside a transcript folder. The archive folder is never created,
//! and processing state is not reset, as Python's CLI does not reset it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::store::SELECT_SESSIONS;
use crate::transcript_restore::RestoreError;
use crate::transcript_service::TranscriptHost;
use crate::transcripts::raw_read::archive_file_name;

/// Python's reason for an archive without a usable row.
pub const NO_SESSION: &str = "no session/path";
/// Python's reason for any restore that did not happen.
pub const ORIGINAL_EXISTS: &str = "original exists";
/// The recorded path lies outside the transcript folders, or is a link or not a regular file.
pub const OUTSIDE_FOLDERS: &str = "outside transcript folders";

/// One archive's outcome, in Python's item shapes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreItem {
    Restored { session_id: Uuid, path: String },
    NoSession { external_id: String },
    OriginalExists { session_id: Uuid },
    OutsideFolders { session_id: Uuid },
}

impl RestoreItem {
    /// Python's dict for this item, keys in Python's order.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Restored { session_id, path } => {
                json!({"session_id": session_id, "path": path, "status": "restored"})
            }
            Self::NoSession { external_id } => {
                json!({"external_id": external_id, "status": "skipped", "reason": NO_SESSION})
            }
            Self::OriginalExists { session_id } => {
                json!({"session_id": session_id, "status": "skipped", "reason": ORIGINAL_EXISTS})
            }
            Self::OutsideFolders { session_id } => {
                json!({"session_id": session_id, "status": "skipped", "reason": OUTSIDE_FOLDERS})
            }
        }
    }
}

/// A batch that stopped: a failed row read, or an archive folder that could not be listed.
#[derive(Debug, thiserror::Error)]
pub enum RestoreAllError {
    #[error("session lookup failed")]
    Lookup(#[source] TransactionError),
    #[error("archive folder could not be listed")]
    Scan(#[source] std::io::Error),
}

/// Restore every archive for `machine`, already proven to be this hub's. `lookup` reads the row
/// for one external id; the route passes [`owned_row_by_external_id`].
///
/// Archives are taken in name order. The first failed row read ends the batch: what was
/// restored before it stays on disk, and a rerun reports it as `original exists`.
pub async fn restore_all<L>(
    host: &TranscriptHost,
    config: Option<&ConfigEpoch>,
    machine: Uuid,
    mut lookup: L,
) -> Result<Vec<RestoreItem>, RestoreAllError>
where
    L: AsyncFnMut(&str) -> Result<Option<SessionRow>, TransactionError>,
{
    let root = host.archive_root(config);
    let names = host
        .blocking(move || archive_names(&root))
        .await
        .and_then(|names| names)
        .map_err(RestoreAllError::Scan)?;
    let mut items = Vec::with_capacity(names.len());
    for name in names {
        let external_id = name
            .strip_suffix(ARCHIVE_SUFFIX)
            .unwrap_or_default()
            .to_owned();
        // Python's lookup finds no row for an id that names no single archive file.
        if archive_file_name(&external_id).is_none() {
            items.push(RestoreItem::NoSession { external_id });
            continue;
        }
        let row = lookup(&external_id)
            .await
            .map_err(RestoreAllError::Lookup)?
            .filter(|row| row.machine_id == machine);
        let destination = row
            .as_ref()
            .and_then(|row| row.transcript_path.clone().filter(|path| !path.is_empty()));
        let (Some(row), Some(destination)) = (row, destination) else {
            items.push(RestoreItem::NoSession { external_id });
            continue;
        };
        let session_id = row.id;
        let Ok(owned) = host.owned(row, config) else {
            items.push(RestoreItem::NoSession { external_id });
            continue;
        };
        items.push(
            match owned
                .restore_listed(host, PathBuf::from(&destination))
                .await
            {
                Ok(_) => RestoreItem::Restored {
                    session_id,
                    path: destination,
                },
                Err(RestoreError::UnsafeDestination) => RestoreItem::OutsideFolders { session_id },
                Err(_) => RestoreItem::OriginalExists { session_id },
            },
        );
    }
    Ok(items)
}

const ARCHIVE_SUFFIX: &str = ".jsonl.gz";

/// The UTF-8 entry names in `root` that end in `.jsonl.gz`, in byte order. Only names are read,
/// so a folder or link with the suffix is listed as Python's glob lists it. A missing root lists
/// nothing and is not created.
fn archive_names(root: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Ok(name) = entry?.file_name().into_string()
            && name.ends_with(ARCHIVE_SUFFIX)
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// The most recently updated row of `machine` with this external id.
pub async fn owned_row_by_external_id(
    pool: &Pool,
    external_id: &str,
    machine: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    pool.transaction(None, async |tx| newest_row(tx, external_id, machine).await)
        .await
}

async fn newest_row(
    tx: &Transaction<'_>,
    external_id: &str,
    machine: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    let statement = format!(
        "{SELECT_SESSIONS} WHERE s.external_id = $1 AND s.machine_id = $2
         ORDER BY s.updated_at DESC NULLS LAST, s.id LIMIT 1"
    );
    tx.query_opt_as(&statement, &[&external_id, &machine]).await
}
