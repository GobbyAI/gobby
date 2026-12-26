//! The locked half of `_attach_conversation_unchecked`, owned by one spawned task: it awaits
//! the durable target and queue transaction, then publishes holder, offset and managed flag.
//! It owns the gate too, so a dropped caller never splits the outcome.

use std::sync::{Mutex, PoisonError};

use uuid::Uuid;

use super::clear::{Gate, commit_unknown};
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

/// Retires the managed queue with the target before the local holder becomes visible.
async fn publish(
    comms: &dyn BindingComms,
    state: &Mutex<BindingState>,
    claim: Claim,
) -> Result<(), BindingError> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let key = claim.key;
    let session_id = claim.session_id;
    let previous = lock().holder(&key);
    let is_new_holder = claim.switching || previous != Some(session_id);
    let displaced = previous.filter(|&old| claim.switching && old != session_id);
    if claim.managed {
        let retire: Vec<_> = is_new_holder
            .then_some(session_id)
            .into_iter()
            .chain(displaced)
            .collect();
        if let Err(error) = comms
            .set_telegram_agent_target(
                key.channel_id,
                &key.conversation_id,
                Some(session_id),
                &retire,
            )
            .await
        {
            if commit_unknown(&error) {
                let mut state = lock();
                state.remove(&key);
                state.managed.remove(&key);
            }
            return Err(error.into());
        }
    } else if is_new_holder {
        comms.cancel_transcript_messages(session_id).await?;
    }
    {
        let mut state = lock();
        if claim.managed {
            state.managed.insert(key.clone());
        }
        // Published with the holder, so a failed write keeps the prior offset.
        if is_new_holder {
            state.mirror_offsets.insert(session_id, claim.offset);
        }
        if claim.switching {
            // Python's pop-then-assign: the key goes last.
            state.remove(&key);
            state.holders.push((key, session_id));
        } else {
            state.set_holder(key, session_id);
        }
    }
    if !claim.managed
        && let Some(displaced) = displaced
        && comms.cancel_transcript_messages(displaced).await.is_err()
    {
        cancel_failed(displaced);
    }
    Ok(())
}
