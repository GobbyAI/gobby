//! Hub sender for one remote workspace merge request.

use super::failure;
use crate::{
    node_commands as wire,
    nodes::{HubNodes, registry::FencedRequestError},
};
use gobby_agents::effects::{
    DeliveryStage, EffectFailure, MergeOutcome, WorkspaceMerge, WorkspaceMode,
};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const MERGE_TIMEOUT: Duration = Duration::from_secs(250);

pub(super) async fn send(
    nodes: Option<&HubNodes>,
    pool: &Pool,
    machine: Uuid,
    request: WorkspaceMerge,
) -> Result<MergeOutcome, EffectFailure> {
    let authority_lost = |stage| failure("write_authority_lost", Some(stage));
    let fence = match FenceCapture::current() {
        Some(_) => {
            FenceCapture::current_for(pool).ok_or_else(|| authority_lost(DeliveryStage::None))?
        }
        None => pool.capture_fence(),
    };
    fence
        .with_current_binding(pool, || ())
        .map_err(|_| authority_lost(DeliveryStage::None))?;
    let offline = || failure("node_offline", Some(DeliveryStage::None));
    let sender = nodes
        .and_then(|nodes| nodes.registry.command_sender(machine))
        .ok_or_else(offline)?;
    let id = Uuid::new_v4();
    let frame = wire::MergeCommand {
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
    };
    let reply = match sender
        .request_merge(id, frame, pool, &fence, Instant::now() + MERGE_TIMEOUT)
        .await
    {
        Err(FencedRequestError::AuthorityLost) => return Err(authority_lost(DeliveryStage::None)),
        Err(FencedRequestError::NotQueued) => return Err(offline()),
        Err(FencedRequestError::QueueTimedOut) => {
            return Err(failure("node_timeout", Some(DeliveryStage::None)));
        }
        Err(FencedRequestError::ReplyLost) => None,
        Ok(reply) => Some(reply),
    };
    if !fence.is_current() {
        return Err(authority_lost(DeliveryStage::Partial));
    }
    let invalid = || failure("invalid_reply", Some(DeliveryStage::Partial));
    match reply {
        Some(wire::ReplyFrame::Ok(reply)) => match reply.result {
            wire::ReplyResult::Merge(result) => outcome(result).ok_or_else(invalid),
            _ => Err(invalid()),
        },
        Some(wire::ReplyFrame::Err(reply)) => Err(EffectFailure {
            code: reply.error.code,
            stage: reply.error.stage.map(|stage| match stage {
                wire::Stage::None => DeliveryStage::None,
                wire::Stage::Partial => DeliveryStage::Partial,
            }),
        }),
        None => Err(failure("node_reply_lost", Some(DeliveryStage::Partial))),
    }
}

fn outcome(result: wire::MergeResult) -> Option<MergeOutcome> {
    use wire::MergeOutcome as WireOutcome;

    Some(match result.outcome {
        WireOutcome::Merged => MergeOutcome::Merged {
            merge_sha: result.merge_sha.filter(|sha| full_oid(sha))?,
            target_head_sha: result.target_head_sha.filter(|sha| full_oid(sha))?,
        },
        WireOutcome::AlreadyMerged => MergeOutcome::AlreadyMerged {
            target_head_sha: result.target_head_sha.filter(|sha| full_oid(sha))?,
        },
        WireOutcome::Conflict => MergeOutcome::Conflict {
            conflicted_files: result.conflicted_files,
        },
        WireOutcome::TargetDirty => MergeOutcome::TargetDirty {
            dirty_paths: result.dirty_paths,
        },
        WireOutcome::Busy => MergeOutcome::Busy,
    })
}

fn full_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}
