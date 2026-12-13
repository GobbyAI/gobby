//! Read foreign-owned dirty paths for stop validation coverage.

use super::FactReads;
use super::ownership_evidence::Paths;
use super::reads::CleanLedgerRelease;

pub(super) async fn foreign_owned_dirty_paths(
    _reads: &dyn FactReads,
    _session_id: &str,
    _project_path: &str,
) -> (Paths, Vec<CleanLedgerRelease>) {
    (Paths::new(), Vec::new())
}

#[cfg(test)]
#[path = "stop_foreign_paths_tests.rs"]
mod tests;
