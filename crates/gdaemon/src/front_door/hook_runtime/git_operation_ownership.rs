//! The dormant hook owner for Git-operation reservations and completion evidence.

use std::collections::BTreeMap;
use std::fmt;

use gobby_core::route_family::BoxFut;
use gobby_workflows::evidence::receipt::BackgroundReceipt;
use serde_json::{Map, Value};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// The stored session and machine established by hook admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitOperationScope {
    pub session_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Debug, Eq, PartialEq)]
pub enum GitOperationError {
    Refused(String),
    Unavailable,
}

impl fmt::Display for GitOperationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => formatter.write_str(reason),
            Self::Unavailable => formatter.write_str("Git operation ownership is unavailable"),
        }
    }
}

impl std::error::Error for GitOperationError {}

/// Dirty paths are present even when their file digest is unavailable.
pub type DirtyHashes = BTreeMap<String, Option<String>>;

/// The host applies the change under the session variable lock and writes on success.
pub type OperationChange<'a> =
    Box<dyn FnOnce(&mut Map<String, Value>) -> Result<bool, GitOperationError> + Send + 'a>;

pub trait GitOperationHost: Send + Sync {
    fn read_entries(
        &self,
        scope: GitOperationScope,
    ) -> BoxFut<'_, Result<Map<String, Value>, GitOperationError>>;

    fn mutate_entries<'a>(
        &'a self,
        scope: GitOperationScope,
        change: OperationChange<'a>,
    ) -> BoxFut<'a, Result<(), GitOperationError>>;

    fn operation_identity<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, GitOperationError>>;

    fn worktree_digests<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<DirtyHashes>, GitOperationError>>;

    fn live_peer_owns<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
        identity: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, GitOperationError>>;
}

/// Coordinates the admitted BeforeTool and AfterTool calls for one operation.
pub struct GitOperationOwnership<'a> {
    _host: &'a dyn GitOperationHost,
}

impl<'a> GitOperationOwnership<'a> {
    pub fn new(host: &'a dyn GitOperationHost) -> Self {
        Self { _host: host }
    }

    pub async fn begin_git_operation_call(
        &self,
        _scope: GitOperationScope,
        _execution_id: &str,
        _roots: &[&str],
    ) -> Result<(), GitOperationError> {
        Ok(())
    }

    pub async fn cancel_git_operation_call(
        &self,
        _scope: GitOperationScope,
        _execution_id: &str,
    ) -> Result<(), GitOperationError> {
        Ok(())
    }

    pub async fn defer_git_operation_call(
        &self,
        _scope: GitOperationScope,
        _execution_id: &str,
        _receipt: &BackgroundReceipt,
        _job_tree: Option<&Map<String, Value>>,
    ) -> Result<(), GitOperationError> {
        Ok(())
    }

    pub async fn finish_git_operation_call(
        &self,
        _scope: GitOperationScope,
        _execution_id: &str,
    ) -> Result<(), GitOperationError> {
        Ok(())
    }
}
