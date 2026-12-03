//! Checkout selection and session Git read projections.

use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use uuid::Uuid;

use crate::ports::ProjectScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckoutMode {
    None,
    Worktree,
    Clone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub directory: PathBuf,
    pub project_id: Uuid,
    pub base_ref: String,
    pub mode: CheckoutMode,
    pub base_branch: Option<String>,
    pub base_tip: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckoutSession {
    pub id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

pub trait CheckoutRead: Send + Sync {
    /// Read workspace metadata. Filesystem and Git access belong to the caller after scope checks.
    fn isolated_workspace(
        &self,
        session: CheckoutSession,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<Option<Workspace>, DomainError>>;

    fn primary_checkout(
        &self,
        project_id: Uuid,
        machine_id: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>>;
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: char,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitWindow {
    pub since: DateTime<FixedOffset>,
    pub until: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize)]
pub struct SessionCommit {
    pub hash: String,
    pub message: String,
    pub timestamp: String,
}

#[derive(Debug, Serialize)]
pub struct CommitTimeframe {
    pub since: String,
    pub until: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum SessionCommits {
    Found {
        success: bool,
        session_id: Uuid,
        commits: Vec<SessionCommit>,
        count: usize,
        timeframe: CommitTimeframe,
    },
    Failed {
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
    },
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Missing,
        "Session working directory not found",
    )
}

pub async fn resolve_changes_workspace(
    _session: Option<CheckoutSession>,
    _serving_machine: Uuid,
    _scope: ProjectScope,
    _owner: &dyn CheckoutRead,
) -> Result<Workspace, DomainError> {
    Err(unavailable())
}

pub async fn changed_files(_workspace: &Workspace) -> Result<Vec<ChangedFile>, DomainError> {
    Ok(Vec::new())
}

pub async fn file_diff(_workspace: &Workspace, _path: &str) -> Result<String, DomainError> {
    Err(unavailable())
}

pub fn is_safe_relative_path(_directory: &Path, _path: &Path) -> bool {
    false
}

pub async fn detail_commit_count(
    _session: Option<CheckoutSession>,
    _serving_machine: Uuid,
    _scope: ProjectScope,
    _window: &CommitWindow,
    _owner: &dyn CheckoutRead,
) -> i64 {
    0
}

pub async fn get_session_commits(
    _pool: &Pool,
    _reference: &str,
    _project_id: Option<Uuid>,
    _serving_machine: Uuid,
    _max_commits: i64,
    _owner: &dyn CheckoutRead,
) -> Result<SessionCommits, DomainError> {
    Ok(SessionCommits::Failed {
        success: false,
        session_id: None,
        error: "Session manager not available".into(),
        stderr: None,
    })
}
