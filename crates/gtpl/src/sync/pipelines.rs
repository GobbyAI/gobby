//! Bundled pipeline publication.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

/// One enumerated pipeline candidate, including any asset read failure.
pub struct PipelineFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for a single scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PipelineSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Reconcile installed pipeline rows from an enumerated bundle.
pub async fn sync_bundled_pipelines(
    _pool: &Pool,
    _files: &[PipelineFile<'_>],
) -> PipelineSyncReport {
    PipelineSyncReport::default()
}
