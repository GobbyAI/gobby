//! Bundled agent definition publication.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

/// One enumerated agent candidate, including any asset read failure.
pub struct AgentFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counts and errors for one scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AgentSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub shadowed: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of bundled agent candidates.
pub async fn sync_bundled_agents(_pool: &Pool, _files: &[AgentFile<'_>]) -> AgentSyncReport {
    AgentSyncReport::default()
}
