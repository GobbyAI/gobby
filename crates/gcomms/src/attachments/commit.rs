//! The locked half of `_attach_conversation_unchecked`, owned by one spawned task: it awaits
//! the durable write (the commit point), publishes holder, offset and managed flag, then
//! cancels as cleanup. It owns the gate too, so a dropped caller never splits the outcome.

use std::sync::{Mutex, PoisonError};

use uuid::Uuid;

use super::clear::Gate;
use super::{BindingComms, BindingError, BindingState, Claim, ConversationBindings, Refusal};

/// A transcript cancel that failed after its binding committed: logged, never refused.
fn cancel_failed(session_id: Uuid) {
    tracing::warn!(
        %session_id,
        error_kind = "transcript_cancel",
        "communications attachment kept after its transcript cancel failed"
    );
}

impl ConversationBindings {
    /// Checks the claim's holders under the gate in `gate`, then hands the claim and the gate
    /// to the commit task and waits for it; the gate comes back when the task finishes.
    pub(super) async fn commit(
        &self,
        claim: Claim,
        gate: &mut Option<Gate>,
    ) -> Result<(), BindingError> {
        let key = &claim.key;
        if !claim.switching {
            let holder = self
                .attached_session(key.channel_id, &key.conversation_id)
                .await?;
            if holder.is_some_and(|holder| holder != claim.session_id) {
                return Err(Refusal::HeldByAnotherSession.into());
            }
        }
        if self.state().holds_elsewhere(key, claim.session_id) {
            return Err(Refusal::SessionAttachedElsewhere.into());
        }
        self.owned(gate, move |comms, state| {
            Box::pin(async move { publish(comms.as_ref(), &state, claim).await })
        })
        .await
    }
}

/// Writes the claim, publishes it, then cancels the transcript queues it displaced.
async fn publish(
    comms: &dyn BindingComms,
    state: &Mutex<BindingState>,
    claim: Claim,
) -> Result<(), BindingError> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let key = claim.key;
    let session_id = claim.session_id;
    if claim.managed {
        comms
            .set_telegram_agent_target(key.channel_id, &key.conversation_id, Some(session_id))
            .await?;
    }
    let is_new_holder = claim.switching || lock().holder(&key) != Some(session_id);
    // An unmanaged claim has written nothing durable, so its cancel failure still refuses.
    if !claim.managed && is_new_holder {
        comms.cancel_transcript_messages(session_id).await?;
    }
    let previous = {
        let mut state = lock();
        if claim.managed {
            state.managed.insert(key.clone());
        }
        // Published with the holder, so a failed write keeps the prior offset.
        if is_new_holder {
            state.mirror_offsets.insert(session_id, claim.offset);
        }
        let previous = state.holder(&key);
        if claim.switching {
            // Python's pop-then-assign: the key goes last.
            state.remove(&key);
            state.holders.push((key, session_id));
        } else {
            state.set_holder(key, session_id);
        }
        previous
    };
    // The claim is committed and published: a cancel failure from here is only logged.
    let mut displaced = Vec::new();
    if claim.managed && is_new_holder {
        displaced.push(session_id);
    }
    if claim.switching {
        displaced.extend(previous.filter(|&previous| previous != session_id));
    }
    for session_id in displaced {
        if comms.cancel_transcript_messages(session_id).await.is_err() {
            cancel_failed(session_id);
        }
    }
    Ok(())
}
