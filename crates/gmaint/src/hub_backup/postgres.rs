//! PostgreSQL archive capture.

use std::collections::BTreeMap;
use std::path::Path;

use gobby_core::child::CancelSignal;
use serde::Serialize;
use serde_json::{Map, Value};

use super::manifest::{ArtifactRecord, SourceIdentity};
use crate::postgres_backup::PostgresBackup;
use crate::postgres_backup::target::Target;

/// The database archive inside a hub backup.
pub const DUMP_PATH: &str = "postgres/gobby.dump";
/// The cluster globals inside a hub backup.
pub const GLOBALS_PATH: &str = "postgres/globals.sql";

const UNWRITTEN: &str = "the PostgreSQL capture is not written yet";

/// A role that the restore target must have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceRole {
    pub rolname: String,
    pub rolsuper: bool,
    pub rolcanlogin: bool,
}

/// What the source database holds, for the comparison after a restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub identity: SourceIdentity,
    pub schema_head: i64,
    pub row_counts: BTreeMap<String, i64>,
    pub object_counts: BTreeMap<String, i64>,
    pub roles: Vec<SourceRole>,
}

/// The files of a finished capture and the store's manifest details.
#[derive(Clone, Debug, PartialEq)]
pub struct Captured {
    pub artifacts: Vec<ArtifactRecord>,
    pub details: Map<String, Value>,
}

/// Reads what the source database holds.
pub async fn inventory(_database_url: &str) -> Result<Inventory, String> {
    Err(UNWRITTEN.into())
}

/// Revokes every managed login of a restored database, whose seats no longer exist.
pub async fn drain_restored_principals(_database_url: &str) -> Result<i64, String> {
    Err(UNWRITTEN.into())
}

/// Dumps the database and the cluster globals into the staging directory. Logins of ended runs
/// are revoked first; those of live seats stay.
pub async fn capture(
    _runner: &PostgresBackup,
    _target: &Target,
    _staging: &Path,
    _cancel: &CancelSignal,
) -> Result<Captured, String> {
    Err(UNWRITTEN.into())
}

/// Copies the allow-audit log and its numbered rotations into the staging directory.
pub fn archive_allow_audit_logs(
    _logs: &Path,
    _staging: &Path,
) -> Result<Vec<ArtifactRecord>, String> {
    Err(UNWRITTEN.into())
}
