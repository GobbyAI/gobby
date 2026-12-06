//! Task annotation writes: artifact pointers, description sections and declared
//! affected files (src/gobby/storage/tasks/_artifacts.py:114-311,
//! src/gobby/mcp_proxy/tools/tasks/_artifacts.py:104-274,
//! src/gobby/storage/task_affected_files.py:90-118).
//!
//! Each entry point runs in one fenced `Pool::transaction`: a refusal or a failed
//! statement commits nothing, and a write under a revoked lease refuses before
//! any statement runs. Caller checks (claim authority, the S1 caller wait) stay
//! with the tool layer.

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};

use super::WriteError;

/// The isolation artifact family `clear_isolation_pair` clears
/// (`worktree_path`, `worktree_id` or `clone_path`, `clone_id`, each with
/// `base_commit_sha`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationFamily {
    Worktree,
    Clone,
}

/// Set every artifact field in `fields` on `task_id`'s `task_artifacts` row,
/// creating the row when absent, as one atomic write.
///
/// The whole batch is validated against the merged row before anything is
/// written: an unknown field name is `WriteError::Invalid` with Python's text,
/// and a violated pair, exclusivity, base or rounds rule is
/// `WriteError::ArtifactConstraint` with Python's predicate and message. A batch
/// that mixes valid and invalid fields therefore leaves the row unchanged.
/// Success returns the artifact payload in `files::get_artifacts`' shape.
pub async fn set_artifacts_atomic(
    _pool: &Pool,
    _task_id: &str,
    _fields: &Map<String, Value>,
) -> Result<Map<String, Value>, WriteError> {
    Err(WriteError::NotImplemented("set_artifacts_atomic"))
}

/// Clear `family`'s path and id together with `base_commit_sha`, through the
/// same atomic write as `set_artifacts_atomic`.
pub async fn clear_isolation_pair(
    _pool: &Pool,
    _task_id: &str,
    _family: IsolationFamily,
) -> Result<Map<String, Value>, WriteError> {
    Err(WriteError::NotImplemented("clear_isolation_pair"))
}

/// Append `## {heading}` with `body` to `task_id`'s description unless a section
/// with that heading is already present. Returns whether it appended. A blank
/// heading is `WriteError::Invalid("heading must not be blank")`; a missing task
/// is `WriteError::NotFound`.
pub async fn append_description_section(
    _pool: &Pool,
    _task_id: &str,
    _heading: &str,
    _body: &str,
) -> Result<bool, WriteError> {
    Err(WriteError::NotImplemented("append_description_section"))
}

/// Replace `task_id`'s declared scope (`manual`, `expansion` and `hypothesis`
/// rows) with `files` as `manual` rows, keeping `observed` rows; a file already
/// observed becomes `manual`. An empty `files` clears the declared scope.
/// Returns the stored paths in first-seen order with duplicates dropped.
pub async fn replace_declared_files(
    _pool: &Pool,
    _task_id: &str,
    _files: &[String],
) -> Result<Vec<String>, WriteError> {
    Err(WriteError::NotImplemented("replace_declared_files"))
}
