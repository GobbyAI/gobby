//! PostgreSQL globals capture.

use std::path::Path;

use gobby_core::child::CancelSignal;

use crate::postgres_backup::PostgresBackup;
use crate::postgres_backup::target::Target;

/// Replays captured globals into the target's cluster. Roles that exist stay, and every role
/// keeps the password that it has there.
pub async fn replay(
    _runner: &PostgresBackup,
    _target: &Target,
    _globals: &Path,
    _expected_sha256: &str,
    _cancel: &CancelSignal,
) -> Result<(), String> {
    Err("the PostgreSQL globals replay is not written yet".into())
}
