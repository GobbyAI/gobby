//! Dirty edit ownership. The lifecycle binds this fact once the required reads are served.

use serde_json::{Map, Value};

use super::FactReads;
use super::reads::CleanLedgerRelease;

pub(super) struct DirtyEditInput<'a> {
    pub(super) write_tool: bool,
    pub(super) shell_tool: bool,
    /// Effective tool cwd, resolved by the admitted event host.
    pub(super) cwd: Option<&'a str>,
    pub(super) session_id: &'a str,
    pub(super) project_id: &'a str,
    pub(super) execution_id: Option<&'a str>,
    pub(super) paths: &'a Map<String, Value>,
    pub(super) variables: Option<&'a Map<String, Value>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct DirtyEditConflict {
    pub(super) reason: String,
    pub(super) releases: Vec<CleanLedgerRelease>,
}

pub(super) async fn foreign_dirty_edit_conflict(
    _reads: &dyn FactReads,
    _input: DirtyEditInput<'_>,
) -> DirtyEditConflict {
    DirtyEditConflict::default()
}

#[cfg(test)]
#[path = "foreign_dirty_edit_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ownership_oracle_tests.rs"]
pub(super) mod ownership_oracle_tests;
