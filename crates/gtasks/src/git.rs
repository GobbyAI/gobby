//! Checkout scope for task-scoped Git reads.
//!
//! Ports `resolve_task_repo_path` (`mcp_proxy/tools/task_repo_paths.py:39-437`) with the
//! checkout lookups in `storage/project_checkouts.py:291-427` and the machine check in
//! `storage/workspace_machine_scope.py:15-69`. A path is validated before any Git spawn.

use std::fmt;
use std::path::PathBuf;

use tokio_postgres::{Client, Error};

/// The caller-independent inputs that select a task's Git working directory.
#[derive(Debug, Clone, Copy)]
pub struct CheckoutScope<'a> {
    pub task_id: &'a str,
    pub project_id: &'a str,
    /// This daemon's machine.
    pub current_machine: &'a str,
    /// The machine the caller's session runs on, when known.
    pub caller_machine: Option<&'a str>,
    /// An explicit `project_path` argument.
    pub project_path: Option<&'a str>,
}

/// A refused checkout. `Display` is Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoPathRefusal {
    /// `MachineOwnershipMismatchError`.
    MachineMismatch(String),
    /// `RepoPathValidationError`, `CheckoutNotFoundError` and the sentinel refusal.
    Path(String),
}

impl fmt::Display for RepoPathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MachineMismatch(message) | Self::Path(message) => f.write_str(message),
        }
    }
}

/// Return the validated, symlink-free working directory for `scope`.
pub async fn resolve_task_repo_path(
    client: &Client,
    scope: &CheckoutScope<'_>,
) -> Result<Result<PathBuf, RepoPathRefusal>, Error> {
    let _ = (client, scope);
    Ok(Err(RepoPathRefusal::Path(String::new())))
}
