//! The pending interaction store as a terminal session's question sees it: every call runs under
//! the proof its hook delivery was admitted with.
//!
//! Every error is fixed text, because a store error can name a relation or the hub's address.

use std::sync::Arc;
use std::time::Duration;

use gobby_comms::telegram_questions::{
    InteractionResult, NewInteraction as Question, PendingInteractions, QuestionError,
};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use super::{IngressAuthority, NewInteraction, PendingInteractionStore};

/// The store for one delivery's question.
pub(super) struct QuestionInteractions {
    pub(super) store: Arc<PendingInteractionStore>,
    pub(super) proof: IngressAuthority,
    pub(super) deadline: Instant,
    pub(super) write_timeout: Duration,
}

impl QuestionInteractions {
    fn admitted(&self) -> bool {
        match &self.proof {
            IngressAuthority::Native(capture) => capture.is_current(),
            IngressAuthority::Worker(leg) => leg.allows_interaction(),
        }
    }
}

fn failed(text: &str) -> QuestionError {
    QuestionError::Pending(text.to_owned())
}

impl PendingInteractions for QuestionInteractions {
    /// Stores the row under a proof that still holds, then checks the proof once more: a question
    /// whose lease ended meanwhile is expired and never sent.
    fn create<'a>(&'a self, question: Question<'a>) -> BoxFut<'a, Result<Uuid, QuestionError>> {
        Box::pin(async move {
            if !self.admitted() {
                return Err(failed("the question lost its authority"));
            }
            let timeout_seconds = u32::try_from(question.timeout_seconds)
                .map_err(|_| failed("the question's time limit is out of range"))?;
            let held = self
                .store
                .create_admitted(
                    NewInteraction {
                        session_id: question.session_id,
                        kind: question.kind,
                        provider: question.provider,
                        tool_name: Some(question.tool_name),
                        payload: question.payload,
                        timeout_seconds,
                    },
                    self.proof.clone(),
                    self.deadline,
                    self.write_timeout,
                )
                .await
                .map_err(|_| failed("the question could not be stored"))?;
            if self.admitted() {
                return Ok(held.detach());
            }
            // The expire runs outside this lease, so the next one closes the row. With no lease
            // it fails, and the next startup's expiry closes it.
            if self.store.expire(held.id()).await.is_err() {
                tracing::debug!(interaction_id = %held.id(), "could not expire an unsent question");
            }
            Err(failed("the question lost its authority"))
        })
    }

    fn wait(&self, interaction_id: Uuid) -> BoxFut<'_, InteractionResult> {
        Box::pin(async move {
            let mut answer = self.store.wait(interaction_id).await;
            InteractionResult {
                decision: answer["decision"].as_str().unwrap_or_default().to_owned(),
                response: Some(answer["response"].take()).filter(|response| !response.is_null()),
            }
        })
    }

    /// Resolves for the lease the answer was admitted under, never for a later one.
    fn resolve<'a>(
        &'a self,
        interaction_id: Uuid,
        decision: &'a str,
        response: Value,
    ) -> BoxFut<'a, Result<bool, QuestionError>> {
        Box::pin(async move {
            if FenceCapture::current().is_some_and(|lease| !lease.is_current()) {
                return Err(failed("the answer lost its authority"));
            }
            self.store
                .resolve(interaction_id, decision, Some(response))
                .await
                .map_err(|_| failed("the question could not be resolved"))
        })
    }

    fn expire(&self, interaction_id: Uuid) -> BoxFut<'_, Result<(), QuestionError>> {
        Box::pin(async move {
            let expired = self.store.expire(interaction_id).await;
            // After a failed send nobody waits, so nothing else would drop the waiter.
            self.store.forget_unclaimed(interaction_id);
            expired.map_err(|_| failed("the question could not be expired"))
        })
    }
}
