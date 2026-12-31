//! Payloads for the next workspace wire group. The node channel owns its envelope and version.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::WorkspaceMode;

/// A workspace operation before the node channel adds its versioned envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", content = "payload", deny_unknown_fields)]
pub enum WorkspaceAction {
    #[serde(rename = "workspace.create")]
    Create(CreateWorkspace),
    #[serde(rename = "workspace.clone")]
    Clone(CreateWorkspace),
    #[serde(rename = "workspace.open")]
    Open(OpenWorkspace),
    #[serde(rename = "workspace.commit")]
    Commit(CommitWorkspace),
}

/// Create a worktree or clone. The node chooses the path under its project root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspace {
    pub project_id: Uuid,
    pub source_root: String,
    pub workspace_id: Uuid,
    pub branch_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

/// Select the registered project checkout or a managed workspace belonging to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutLocator {
    pub project_id: Uuid,
    pub source_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceLocator>,
}

/// The hub's selected workspace row. The node still validates its local ownership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLocator {
    pub workspace_id: Uuid,
    pub mode: WorkspaceMode,
    pub path: String,
}

/// Open a shell through the existing terminal owner for this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenWorkspace {
    pub checkout: CheckoutLocator,
}

/// Commit the staged changes of the selected checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitWorkspace {
    pub checkout: CheckoutLocator,
    pub message: String,
}

/// The node's canonical path and branch for the hub's workspace record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatedWorkspace {
    pub workspace_id: Uuid,
    pub path: String,
    pub branch_name: String,
}

/// A terminal the caller can attach through the standard node terminal path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenedWorkspace {
    pub terminal_id: String,
}

/// The commit written on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCommit {
    pub commit_sha: String,
}

#[cfg(test)]
mod tests;
