//! Dispatch workspace operations to the owning node through the command registry.

use std::time::Duration;

use gobby_agents::effects::{
    DeliveryStage, EffectFailure, MergeOutcome, WorkspaceMerge, WorkspaceMode,
};
use uuid::Uuid;

use super::failure;
use crate::{node_commands as wire, nodes::registry::Registry};

pub(super) const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn merge(
    registry: Option<&Registry>,
    machine: Uuid,
    request: WorkspaceMerge,
) -> Result<MergeOutcome, EffectFailure> {
    let sender = registry
        .and_then(|registry| registry.command_sender(machine))
        .ok_or_else(|| failure("node_offline", Some(DeliveryStage::None)))?;
    let id = Uuid::new_v4();
    let frame = wire::CommandFrame::Merge(wire::MergeCommand {
        frame_type: wire::CommandTag,
        v: wire::CONTRACT_VERSION,
        request_id: id.to_string(),
        command: wire::WorkspaceMergeName,
        payload: wire::MergePayload {
            project_id: request.project_id,
            mode: match request.mode {
                WorkspaceMode::Worktree => wire::WorkspaceMode::Worktree,
                WorkspaceMode::Clone => wire::WorkspaceMode::Clone,
            },
            path: request.path,
            branch_name: request.branch_name,
            target_branch: request.target_branch,
            source_root: request.source_root,
        },
    });
    match tokio::time::timeout(REPLY_TIMEOUT, sender.request(id, frame)).await {
        Ok(Some(wire::ReplyFrame::Ok(reply))) => match reply.result {
            wire::ReplyResult::Merge(result) => merge_outcome(result),
            _ => Err(failure("invalid_reply", None)),
        },
        Ok(Some(wire::ReplyFrame::Err(reply))) => Err(EffectFailure {
            code: reply.error.code,
            stage: reply.error.stage.map(|stage| match stage {
                wire::Stage::None => DeliveryStage::None,
                wire::Stage::Partial => DeliveryStage::Partial,
            }),
        }),
        Ok(None) => Err(failure("channel_closed", None)),
        Err(_) => Err(failure("node_timeout", None)),
    }
}

fn merge_outcome(result: wire::MergeResult) -> Result<MergeOutcome, EffectFailure> {
    use wire::MergeOutcome as Outcome;

    let outcome = match (result.outcome, result.merge_sha, result.target_head_sha) {
        (Outcome::Merged, Some(merge_sha), Some(target_head_sha)) => MergeOutcome::Merged {
            merge_sha,
            target_head_sha,
        },
        (Outcome::AlreadyMerged, None, Some(target_head_sha)) => {
            MergeOutcome::AlreadyMerged { target_head_sha }
        }
        (Outcome::Conflict, None, None) => MergeOutcome::Conflict {
            conflicted_files: result.conflicted_files,
        },
        (Outcome::TargetDirty, None, None) => MergeOutcome::TargetDirty {
            dirty_paths: result.dirty_paths,
        },
        (Outcome::Busy, None, None) => MergeOutcome::Busy,
        _ => return Err(failure("invalid_reply", None)),
    };
    Ok(outcome)
}

#[cfg(test)]
mod tests;
