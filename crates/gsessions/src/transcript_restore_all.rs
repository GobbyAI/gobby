//! `gobby sessions restore --all`, ported from `src/gobby/cli/sessions.py`: every archive in the
//! archive folder is restored to its session's recorded transcript path.
//!
//! The batch runs on the daemon for a machine the caller has already proven. Each archive name
//! ending in `.jsonl.gz` names an external id. That id's newest row on this machine gives the
//! destination, which must lie inside a transcript folder. The archive folder is never created,
//! and processing state is not reset, as Python's CLI does not reset it.

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::transcript_service::TranscriptHost;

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
pub async fn restore_all<L>(
    _host: &TranscriptHost,
    _config: Option<&ConfigEpoch>,
    _machine: Uuid,
    _lookup: L,
) -> Result<Vec<RestoreItem>, RestoreAllError>
where
    L: AsyncFnMut(&str) -> Result<Option<SessionRow>, TransactionError>,
{
    // RED 4783: owed by GREEN 4784.
    Ok(Vec::new())
}

/// The most recently updated row of `machine` with this external id.
pub async fn owned_row_by_external_id(
    _pool: &Pool,
    _external_id: &str,
    _machine: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    // RED 4783: owed by GREEN 4784.
    Ok(None)
}
