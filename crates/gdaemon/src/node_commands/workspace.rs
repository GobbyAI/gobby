use serde::{Deserialize, Serialize};

use super::{
    CheckoutStatusName, CommandTag, WorkspaceMergeName, WorkspaceRemoveName, positive_u64,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    Worktree,
    Clone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergePayload {
    pub project_id: String,
    pub mode: WorkspaceMode,
    pub path: String,
    pub branch_name: String,
    pub target_branch: String,
    pub source_root: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovePayload {
    pub project_id: String,
    pub mode: WorkspaceMode,
    pub path: String,
    pub branch_name: String,
    pub source_root: String,
    pub force: bool,
    pub force_delete_branch: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub merged_into: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusPayload {
    pub project_id: String,
    pub root_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "positive_u64")]
    pub v: u64,
    pub request_id: String,
    pub command: WorkspaceMergeName,
    pub payload: MergePayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "positive_u64")]
    pub v: u64,
    pub request_id: String,
    pub command: WorkspaceRemoveName,
    pub payload: RemovePayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "positive_u64")]
    pub v: u64,
    pub request_id: String,
    pub command: CheckoutStatusName,
    pub payload: StatusPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    Merged,
    AlreadyMerged,
    Conflict,
    TargetDirty,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveOutcome {
    Removed,
    Dirty,
    Unmerged,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "MergeResultFields")]
pub struct MergeResult {
    pub outcome: MergeOutcome,
    pub merge_sha: Option<String>,
    pub target_head_sha: Option<String>,
    pub conflicted_files: Vec<String>,
    pub dirty_paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeResultFields {
    outcome: MergeOutcome,
    #[serde(deserialize_with = "Option::deserialize")]
    merge_sha: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    target_head_sha: Option<String>,
    conflicted_files: Vec<String>,
    dirty_paths: Vec<String>,
}

impl TryFrom<MergeResultFields> for MergeResult {
    type Error = &'static str;

    fn try_from(fields: MergeResultFields) -> Result<Self, Self::Error> {
        let heads = matches!(
            fields.outcome,
            MergeOutcome::Merged | MergeOutcome::AlreadyMerged
        );
        if fields.outcome == MergeOutcome::Merged && fields.merge_sha.is_none() {
            return Err("merge_sha is required with outcome merged");
        }
        if fields.outcome != MergeOutcome::Merged && fields.merge_sha.is_some() {
            return Err("merge_sha is set only with outcome merged");
        }
        if heads && fields.target_head_sha.is_none() {
            return Err("target_head_sha is required with outcome merged or already_merged");
        }
        if !heads && fields.target_head_sha.is_some() {
            return Err("target_head_sha is set only with outcome merged or already_merged");
        }
        if !fields.conflicted_files.is_empty() && fields.outcome != MergeOutcome::Conflict {
            return Err("conflicted_files is set only with outcome conflict");
        }
        if !fields.dirty_paths.is_empty() && fields.outcome != MergeOutcome::TargetDirty {
            return Err("dirty_paths is set only with outcome target_dirty");
        }
        Ok(Self {
            outcome: fields.outcome,
            merge_sha: fields.merge_sha,
            target_head_sha: fields.target_head_sha,
            conflicted_files: fields.conflicted_files,
            dirty_paths: fields.dirty_paths,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveResult {
    pub outcome: RemoveOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusResult {
    #[serde(deserialize_with = "Option::deserialize")]
    pub current_branch: Option<String>,
    pub branch_count: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ahead: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub behind: Option<u64>,
}
