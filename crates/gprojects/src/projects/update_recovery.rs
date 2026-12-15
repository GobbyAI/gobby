//! Recovery entry point for an admitted local project checkout.

use std::path::Path;

use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT};
use uuid::Uuid;

/// The checkout cannot provide a coherent project configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryRequired;

/// Resolve any interrupted project metadata update before using this checkout.
pub async fn recover_checkout(
    _pool: &Pool,
    _project: Uuid,
    _machine: Uuid,
    root: &Path,
) -> Result<(), RecoveryRequired> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        project_metadata::lock(&root, MAX_LOCK_WAIT)
            .map(drop)
            .map_err(|_| RecoveryRequired)
    })
    .await
    .map_err(|_| RecoveryRequired)?
}
