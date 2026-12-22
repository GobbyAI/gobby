//! The locked half of `clear_conversation_target`, owned by one spawned task as a commit is:
//! a dropped caller can neither cut the durable clear off nor release the gate while it is
//! pending, so a restore that waits on the gate sees the clear's outcome.

use std::panic::resume_unwind;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::postgres_pool::TransactionError;
use gobby_core::route_family::BoxFut;
use tokio::sync::{OwnedMutexGuard, oneshot};
use uuid::Uuid;

use super::{BindingComms, BindingError, BindingKey, BindingState, ConversationBindings};
use crate::store::StoreError;

/// The gate, owned so a commit task can carry it past a dropped caller.
pub(super) type Gate = OwnedMutexGuard<()>;

/// The body of a gate-owning task.
pub(super) type Work<T> = BoxFut<'static, Result<T, BindingError>>;

impl ConversationBindings {
    /// Clears the conversation while its raw holder is still `expected_session_id`, in a task
    /// that owns the gate in `gate` until the clear resolves.
    pub(super) async fn clear_held(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
        expected_session_id: Uuid,
        gate: &mut Option<Gate>,
    ) -> Result<bool, BindingError> {
        if self.raw_holder(channel_id, conversation_id) != Some(expected_session_id) {
            return Ok(false);
        }
        let key = BindingKey::new(channel_id, conversation_id);
        self.owned(gate, move |comms, state| {
            Box::pin(async move { clear(comms.as_ref(), &state, key, expected_session_id).await })
        })
        .await
    }

    /// Runs `work` in a task that owns the gate in `gate`, so a dropped caller can neither cut
    /// it off nor release the gate before it ends; the gate comes back when the task finishes.
    pub(super) async fn owned<T: Send + 'static>(
        &self,
        gate: &mut Option<Gate>,
        work: impl FnOnce(Arc<dyn BindingComms>, Arc<Mutex<BindingState>>) -> Work<T>,
    ) -> Result<T, BindingError> {
        let work = work(Arc::clone(&self.comms), Arc::clone(&self.state));
        let held = gate.take();
        let (sent, outcome) = oneshot::channel();
        let task = self.comms.spawn_commit(Box::pin(async move {
            drop(sent.send((work.await, held)));
        }));
        match task.await {
            Ok(()) => {}
            Err(error) if error.is_panic() => resume_unwind(error.into_panic()),
            // The runtime is shutting down.
            Err(_) => return Err(BindingError::Unsupported),
        }
        let (result, held) = outcome.await.map_err(|_| BindingError::Unsupported)?;
        *gate = held;
        result
    }
}

/// Cancels the holder's transcript queue, clears memory, then clears the durable target; a
/// definite write failure puts the holder and its flag back where they were.
async fn clear(
    comms: &dyn BindingComms,
    state: &Mutex<BindingState>,
    key: BindingKey,
    expected_session_id: Uuid,
) -> Result<bool, BindingError> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    comms
        .cancel_transcript_messages(expected_session_id)
        .await?;
    // Memory is cleared before the durable clear. The raw remover refuses managed keys, so a
    // managed holder is still this one; an unmanaged one may already be gone.
    let (next, managed) = {
        let mut state = lock();
        let next = state
            .position(key.channel_id, &key.conversation_id)
            .filter(|&at| state.holders[at].1 == expected_session_id)
            .and_then(|at| {
                state.holders.remove(at);
                state.holders.get(at).map(|(next, _)| next.clone())
            });
        (next, state.managed.remove(&key))
    };
    if !managed {
        return Ok(true);
    }
    let Err(error) = comms
        .set_telegram_agent_target(key.channel_id, &key.conversation_id, None)
        .await
    else {
        return Ok(true);
    };
    if let StoreError::Transaction(TransactionError::IndeterminateCommit(_)) = error {
        // The clear may have committed, so memory stays cleared.
        tracing::warn!(
            error_kind = "indeterminate_commit",
            "binding clear kept cleared"
        );
    } else {
        // Nothing was written: the flag and the holder go back where they were.
        let mut state = lock();
        let at = next
            .and_then(|next| state.position(next.channel_id, &next.conversation_id))
            .unwrap_or(state.holders.len());
        state.holders.insert(at, (key.clone(), expected_session_id));
        state.managed.insert(key);
    }
    Err(error.into())
}
