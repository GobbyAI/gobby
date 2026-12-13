//! Read foreign-owned dirty paths for stop validation coverage.

use super::FactReads;
use super::ownership_evidence::{Paths, clean_ledger_releases, covers, dirty_paths};
use super::reads::CleanLedgerRelease;

pub(super) async fn foreign_owned_dirty_paths(
    reads: &dyn FactReads,
    session_id: &str,
    project_path: &str,
) -> (Paths, Vec<CleanLedgerRelease>) {
    let Ok(owners) = reads.live_path_owners(project_path, session_id, None).await else {
        return (Paths::new(), Vec::new());
    };
    let candidates = owners.keys().cloned().collect();
    let Ok(dirty) = dirty_paths(reads, project_path, &candidates).await else {
        return (Paths::new(), Vec::new());
    };
    // Keep the ledger spelling even if Git reports only a child of a held directory.
    let foreign_paths = candidates
        .into_iter()
        .filter(|path| dirty.iter().any(|child| covers(path, child)))
        .collect();
    let releases = clean_ledger_releases(project_path, &owners, &dirty);
    (foreign_paths, releases)
}

#[cfg(test)]
#[path = "stop_foreign_paths_tests.rs"]
mod tests;
