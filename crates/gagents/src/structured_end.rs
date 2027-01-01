//! What follows the ending of a run its own agent asked for, as
//! `_complete_self_terminated_run` does in `src/gobby/mcp_proxy/tools/agents_termination.py`.
//!
//! The claim release is its own fenced write after the ending commits, so a fence lost between
//! them leaves the run ended and the claim held.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::capture::{EndedRun, StoredEnding};
use crate::effects::EffectFailure;
use crate::runs::RunStatus;
use crate::runs::completion::{CompletionDelivery, CompletionHandoff, ComposedResult};
use crate::termination::stored_text;

/// The task store's claim release.
pub trait ClaimRelease: Send + Sync {
    /// Clears the task's claim in its own fenced transaction, and only while `owner` holds it.
    fn release_claim(&self, task_id: Uuid, owner: Uuid) -> BoxFut<'_, Result<(), EffectFailure>>;
}

/// Releases the ended run's task claim after a clean success, then hands its completion off
/// once, with the stored status and error when it did not end in success.
pub(crate) async fn settle(
    claims: &dyn ClaimRelease,
    delivery: &dyn CompletionDelivery,
    run_id: Uuid,
    ended: EndedRun,
    stored: StoredEnding,
    mut result: ComposedResult,
    message: String,
) {
    if ended.status != RunStatus::Success {
        stored_text(ended.status).clone_into(&mut result.status);
        result.error = stored.error;
    } else if stored.terminal_reason.is_none()
        && result.status == "success"
        && let (Some(task_id), Some(owner)) = (stored.task_id, stored.child_session_id)
    {
        // The claim settles before the waiters wake. They still hear of the ended run when the
        // release fails.
        let _ = claims.release_claim(task_id, owner).await;
    }
    // The run is already ended, so a refusal while the daemon stops changes nothing here.
    let _ = delivery
        .deliver_completion(CompletionHandoff::Composed {
            run_id,
            result: Some(result),
            message,
        })
        .await;
}
