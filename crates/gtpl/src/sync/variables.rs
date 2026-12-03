//! Bundled variable publication.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

/// One enumerated variable candidate, including any asset read failure.
pub struct VariableFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for a single scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VariableSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Publish a scan of bundled variable candidates.
pub async fn sync_bundled_variables(
    _pool: &Pool,
    _files: &[VariableFile<'_>],
) -> VariableSyncReport {
    VariableSyncReport::default()
}
