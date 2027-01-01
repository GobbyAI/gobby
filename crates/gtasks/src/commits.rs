//! Task commit linking.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use gobby_core::postgres_pool::{RowError, TransactionError};
use serde::Serialize;

mod authority;
mod history;
mod service;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
pub(crate) mod test_support;

pub(crate) use authority::normalize_checkout_root;
pub(crate) use authority::task_commit::normalize_commit_sha;
pub(crate) use authority::{MACHINE_MISMATCH, Verified, session_provenance, verified};
pub use authority::{auto_link_commits, auto_link_session_commits};
pub use service::{link_task_commit, unlink_task_commit};
pub(crate) use service::{operator_auto_link, operator_link, operator_unlink};

/// A `link_commit` call: the task reference, the commit and this daemon's machine.
#[derive(Debug, Clone, Copy)]
pub struct LinkCommitRequest<'a> {
    pub task_id: &'a str,
    pub commit_sha: &'a str,
    pub candidate: bool,
    pub project_path: Option<&'a Path>,
    pub machine_id: &'a str,
}

/// An `unlink_commit` call: the task reference, the commit, why, and this daemon's machine.
#[derive(Debug, Clone, Copy)]
pub struct UnlinkCommitRequest<'a> {
    pub task_id: &'a str,
    pub commit_sha: &'a str,
    pub reason: &'a str,
    pub project_path: Option<&'a Path>,
    pub machine_id: &'a str,
}

/// Inputs to a task-filtered or project-wide commit history scan.
///
/// On the hook path the session is the ended session whose immutable event
/// supplies the project, machine, timestamp and checkout. The tool path
/// additionally receives the dispatcher's verified caller context.
#[derive(Debug, Clone, Copy)]
pub struct AutoLinkRequest<'a> {
    pub session_id: &'a str,
    pub project_id: &'a str,
    pub machine_id: &'a str,
    pub task_id: Option<&'a str>,
    pub since: Option<&'a str>,
    pub cwd: Option<&'a Path>,
}

/// The same four fields returned by Python's auto-link service.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct AutoLinkResult {
    pub linked_tasks: BTreeMap<String, Vec<String>>,
    pub total_linked: usize,
    pub skipped: usize,
    pub skipped_refs: BTreeMap<String, Vec<String>>,
}

/// A commit operation refused or could not be completed.
#[derive(Debug)]
pub enum CommitError {
    Database(tokio_postgres::Error),
    Transaction(TransactionError),
    Refused {
        code: &'static str,
        message: String,
        details: Option<serde_json::Value>,
    },
    Git(String),
    /// The scan could not read the history (`RuntimeError` in Python, which no tool catches).
    History(String),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(_) => f.write_str("PostgreSQL statement failed"),
            Self::Transaction(error) => error.fmt(f),
            Self::Refused { message, .. } | Self::Git(message) | Self::History(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for CommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Transaction(error) => Some(error),
            Self::Refused { .. } | Self::Git(_) | Self::History(_) => None,
        }
    }
}

impl From<tokio_postgres::Error> for CommitError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<TransactionError> for CommitError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<RowError> for CommitError {
    fn from(error: RowError) -> Self {
        Self::Transaction(error.into())
    }
}

#[cfg(test)]
#[path = "../tests/commits.rs"]
mod tests;
