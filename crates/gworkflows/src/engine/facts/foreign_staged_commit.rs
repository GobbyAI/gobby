//! Staged commit ownership. The lifecycle binds this fact only when all ownership reads are served.

use serde_json::{Map, Value};

use super::FactReads;
use super::reads::CleanLedgerRelease;

pub(super) struct StagedCommitInput<'a> {
    pub(super) shell_tool: bool,
    pub(super) undecodable_input: bool,
    pub(super) command: &'a str,
    /// Effective tool cwd, resolved by the admitted event host before either ownership fact runs.
    pub(super) cwd: Option<&'a str>,
    pub(super) project_path: &'a str,
    pub(super) session_id: &'a str,
    pub(super) variables: Option<&'a Map<String, Value>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct StagedCommitConflict {
    pub(super) reason: String,
    pub(super) releases: Vec<CleanLedgerRelease>,
}

pub(super) async fn foreign_staged_commit_conflict(
    _reads: &dyn FactReads,
    _input: StagedCommitInput<'_>,
) -> StagedCommitConflict {
    StagedCommitConflict::default()
}

#[cfg(test)]
#[path = "foreign_staged_commit_tests.rs"]
mod tests;
