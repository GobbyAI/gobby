//! Bundled prompt definition publication.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

/// A bundled Markdown candidate and its physical install path for provenance.
pub struct PromptFile<'a> {
    pub relative_path: &'a Path,
    pub source_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Counts and diagnostics for a complete prompt scan.
#[derive(Debug, Default)]
pub struct PromptSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of bundled prompts.
pub async fn sync_bundled_prompts(_pool: &Pool, _files: &[PromptFile<'_>]) -> PromptSyncReport {
    PromptSyncReport::default()
}
