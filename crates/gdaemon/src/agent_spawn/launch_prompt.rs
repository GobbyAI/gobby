//! Settlement and retirement for private prompts on local spawns.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::TerminalIncarnation;
use gobby_terminals::write::Coordinator;
use gobby_terminals::write_api::Fence;
use tokio::time::Instant;

use crate::wake_host::{LaunchPromptDelivery, LaunchProof, LaunchRegistration, PROMPT_WINDOW};

#[cfg(test)]
use super::{LAUNCH_PROMPT_UNCONFIRMED, prompt_test_attempt};
use super::{SpawnHost, admission::Attempt, settle};

/// The write route for a prompt the daemon types into a terminal on this machine.
pub struct PromptRoute {
    pub coordinator: Arc<Coordinator>,

    /// Ends the typing once the route is retired. `None` fences nothing.
    pub fence: Option<Fence>,
}

/// Why there is no [`PromptRoute`].
pub enum NoPromptRoute {
    /// Nothing here can type into a terminal, so the prompt never arrives.
    Unpublished,

    /// The terminal host is stopping. That fails no run.
    Retired,
}

impl SpawnHost {
    pub(super) async fn deliver_and_settle_prompt(
        &self,
        prompt: &LaunchRegistration<'_>,
        attempt: &Attempt,
        claim: bool,
        delivery_deadline: Instant,
    ) -> LaunchPromptDelivery {
        let delivery = prompt.deliver(delivery_deadline).await;
        let LaunchPromptDelivery::Confirmed(proof) = delivery else {
            return delivery;
        };
        if self
            .commit_prompt(prompt, attempt, claim, &proof.terminal, Some(&proof))
            .await
        {
            LaunchPromptDelivery::Confirmed(proof)
        } else {
            LaunchPromptDelivery::Unconfirmed(proof.terminal)
        }
    }

    async fn commit_prompt(
        &self,
        prompt: &LaunchRegistration<'_>,
        attempt: &Attempt,
        claim: bool,
        bound: &TerminalIncarnation,
        proof: Option<&LaunchProof>,
    ) -> bool {
        let deadline = Instant::now() + PROMPT_WINDOW;
        while prompt.holds_authority() && Instant::now() < deadline {
            let result = tokio::time::timeout_at(
                deadline,
                self.pool.fenced_transaction_until(
                    deadline.min(Instant::now() + Duration::from_secs(2)),
                    None,
                    async |tx| {
                        let finished =
                            settle::finish_prompt(tx, attempt, claim, bound, proof).await?;
                        anyhow::ensure!(prompt.holds_authority(), "launch prompt lost authority");
                        Ok::<_, anyhow::Error>(finished)
                    },
                ),
            )
            .await;
            match result {
                Ok(Ok(finished)) => return finished,
                Ok(Err(error)) if settle::retry_prompt_settlement(&error) => {
                    tokio::time::sleep_until(
                        deadline.min(Instant::now() + Duration::from_millis(100)),
                    )
                    .await;
                }
                _ => return false,
            }
        }
        false
    }

    pub(super) async fn settle_launch_draft(
        &self,
        prompt: &LaunchRegistration<'_>,
        attempt: &Attempt,
        claim: bool,
        bound: &TerminalIncarnation,
    ) {
        if self
            .commit_prompt(prompt, attempt, claim, bound, None)
            .await
        {
            self.complete_launch_attention(attempt).await;
        } else {
            tracing::warn!(run_id = %attempt.identity.run_id, "launch prompt draft settlement refused");
        }
    }

    #[cfg(test)]
    pub(crate) async fn test_settle_launch_draft(
        &self,
        prompt: &LaunchRegistration<'_>,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: &TerminalIncarnation,
    ) {
        self.settle_launch_draft(prompt, &prompt_test_attempt(identity), false, bound)
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn test_end_unsubmitted_launch(
        &self,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: TerminalIncarnation,
    ) {
        let attempt = prompt_test_attempt(identity);
        self.end_unsubmitted_launch(&attempt, Some(bound), LAUNCH_PROMPT_UNCONFIRMED, false)
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn test_finish_prompt(
        tx: &gobby_core::postgres_pool::Transaction<'_>,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: &TerminalIncarnation,
        proof: Option<&LaunchProof>,
    ) -> anyhow::Result<bool> {
        settle::finish_prompt(tx, &prompt_test_attempt(identity), false, bound, proof).await
    }

    #[cfg(test)]
    pub(crate) async fn test_deliver_and_settle_prompt(
        &self,
        prompt: &LaunchRegistration<'_>,
        identity: crate::hub_launch::composition::LaunchIdentity,
        delivery_deadline: Instant,
    ) -> LaunchPromptDelivery {
        self.deliver_and_settle_prompt(
            prompt,
            &prompt_test_attempt(identity),
            false,
            delivery_deadline,
        )
        .await
    }

    pub(super) async fn end_unsubmitted_launch(
        &self,
        attempt: &Attempt,
        bound: Option<TerminalIncarnation>,
        reason: &'static str,
        clean_isolation: bool,
    ) {
        let id = &attempt.identity;
        let Some(terminal) = id.terminal_id else {
            return;
        };
        let bound = match bound {
            Some(bound) => Some(bound),
            None => self
                .pool
                .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
                .await
                .ok()
                .flatten()
                .filter(|row| {
                    row.agent_run_id == Some(id.run_id)
                        && row.project_id == id.project_id
                        && row.machine_id == id.machine_id
                })
                .map(|row| TerminalIncarnation::from(&row)),
        };
        tracing::warn!(run_id = %id.run_id, reason, "Native launch prompt was not submitted");
        self.retire_prompt_launch(attempt, bound, reason, clean_isolation, false)
            .await;
    }
}
