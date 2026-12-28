//! Dormant owner for the continuation of a confirmed set_handoff compact.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::messaging::mailbox::{HandoffContinuationTarget, Mailbox};
use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{Pool, TransactionError},
    route_family::BoxFut,
};
use gobby_sessions::{
    compact_continuation::{
        CompactSeat, SameTerminal, TakenMarker, complete_compact_continuation,
        confirmed_compact_wait, resolve_compact_seat, restore_marker, take_marker,
        take_marker_for_attempt,
    },
    hook_rows::HookMutationScope,
};
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

// Same pull directive as the mailbox wake and Python's handoff continuation.
const DEFAULT_PROMPT: &str = concat!(
    "Call `get_handoff()` on `gobby-sessions`, follow the returned handoff, then continue. ",
    "Consuming it is allowed and required during a restart or cutover hold; ",
    "do not wait for DAEMON BACK. `wait_for_coordination` and `send_message` stay allowed ",
    "during the hold; keep other held task work paused. ",
    "The previous `set_handoff` succeeded and compacted this session even if the transcript ",
    "shows that call as cancelled; do not call `set_handoff` again unless there is new ",
    "context pressure."
);
const AGY_PROMPT: &str = "Call `get_handoff()` on `gobby-sessions`.";

/// Construct from the settled session row and trusted source for a confirmed compact.
#[derive(Clone)]
pub struct Target {
    pub session_id: Uuid,
    pub external_id: String,
    pub scope: HookMutationScope,
    pub source: SessionSource,
    pub compact: bool,
}

#[derive(Debug)]
pub enum ContinuationError {
    Unavailable(&'static str),
    Storage(TransactionError),
    Mailbox(DomainError),
}

impl std::fmt::Display for ContinuationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(effect) => {
                write!(formatter, "compact continuation {effect} is unavailable")
            }
            Self::Storage(error) => {
                write!(formatter, "compact continuation storage failed: {error}")
            }
            Self::Mailbox(error) => {
                write!(formatter, "compact continuation fallback failed: {error}")
            }
        }
    }
}

impl std::error::Error for ContinuationError {}

pub type Effect<T> = Result<T, ContinuationError>;

pub trait BoundaryWaiter: Send + Sync {
    fn notify<'a>(
        &'a self,
        target: &'a Target,
        proof: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Effect<()>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedDelivery {
    ConfirmedBeforeAgent,
    SubmittedUnconfirmed,
    NotSent,
    Deferred,
}

pub trait Delivery: Send + Sync {
    /// Capture a pane incarnation for the scheduled job. Unbound implementations
    /// can keep using the shared delivery port.
    fn bind_job<'a>(
        &'a self,
        _: &'a Target,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<Arc<dyn Delivery>>> {
        Box::pin(async { None })
    }

    /// Check for a live target pane and acknowledge only the matching daemon
    /// command. Return false when there is no live pane.
    fn acknowledge_command<'a>(
        &'a self,
        target: &'a Target,
        command: &'static str,
    ) -> BoxFut<'a, Effect<bool>>;

    /// A terminal write receipt alone does not confirm delivery. Only the
    /// continuation's own BEFORE_AGENT can yield `ConfirmedBeforeAgent`.
    /// Revalidate the admitted target and its live pane before typing.
    /// On shutdown the owner can drop this future and treat it as unconfirmed.
    /// Do not leave detached work that can issue a new submit after that point.
    fn submit<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>>;
}

pub trait Scheduler: Send + Sync {
    /// Track each accepted job and run it after the SessionStart response.
    /// On shutdown signal the job and await it. Returning an error means the
    /// job was not accepted and will never run.
    fn enqueue(&self, job: ContinuationJob) -> Effect<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheduled {
    NoMarker,
    Accepted,
}

pub struct Owner {
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    boundary: Arc<dyn BoundaryWaiter>,
    delivery: Arc<dyn Delivery>,
    scheduler: Arc<dyn Scheduler>,
}

pub struct ContinuationJob {
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    delivery: Arc<dyn Delivery>,
    target: Target,
    marker: Arc<TakenMarker>,
    confirmed_attempt: Option<String>,
}

impl Owner {
    pub fn new(
        pool: Arc<Pool>,
        mailbox: Arc<Mailbox>,
        boundary: Arc<dyn BoundaryWaiter>,
        delivery: Arc<dyn Delivery>,
        scheduler: Arc<dyn Scheduler>,
    ) -> Self {
        Self {
            pool,
            mailbox,
            boundary,
            delivery,
            scheduler,
        }
    }

    /// Drive this future to settlement once started, even if the client
    /// disconnects or times out. Join it during shutdown: a committed marker
    /// take must reach either enqueue or restore.
    pub async fn schedule(
        &self,
        target: &Target,
        proof: Option<&dyn SameTerminal>,
        now: DateTime<Utc>,
    ) -> Effect<Scheduled> {
        self.schedule_matching(target, proof, now, None).await
    }

    /// A delayed staged-delivery watcher may consume only its own marker.
    pub async fn schedule_for_attempt(
        &self,
        target: &Target,
        proof: Option<&dyn SameTerminal>,
        now: DateTime<Utc>,
        attempt_id: &str,
    ) -> Effect<Scheduled> {
        self.schedule_matching(target, proof, now, Some(attempt_id))
            .await
    }

    async fn schedule_matching(
        &self,
        target: &Target,
        proof: Option<&dyn SameTerminal>,
        now: DateTime<Utc>,
        attempt_id: Option<&str>,
    ) -> Effect<Scheduled> {
        if !target.compact {
            return Ok(Scheduled::NoMarker);
        }
        let proof = if target.source == SessionSource::Agy {
            let Some(attempt_id) = attempt_id else {
                return Ok(Scheduled::NoMarker);
            };
            let confirmed = self
                .pool
                .transaction(None, async |tx| {
                    let receipt = tx
                        .query_opt(
                            "SELECT 1 FROM session_handoff_deliveries AS delivery
                         JOIN session_handoffs AS handoff ON handoff.id = delivery.handoff_id
                         WHERE delivery.attempt_id = $1 AND delivery.boundary_kind = 'compact'
                           AND handoff.session_id = $2 AND delivery.continuation_session_id = $2",
                            &[&attempt_id, &target.session_id],
                        )
                        .await?;
                    Ok::<_, TransactionError>(receipt)
                })
                .await
                .map_err(ContinuationError::Storage)?;
            if confirmed.is_none() {
                return Ok(Scheduled::NoMarker);
            }
            None
        } else {
            proof
        };
        let hook_session = target.session_id;
        let resolved;
        let target = match resolve_compact_seat(
            &self.pool,
            target.scope,
            target.session_id,
            (target.source.as_str(), &target.external_id),
            proof,
        )
        .await
        .map_err(ContinuationError::Storage)?
        {
            CompactSeat::Bound => target,
            CompactSeat::VerifiedOwner { session, external } => {
                resolved = Target {
                    session_id: session,
                    external_id: external,
                    ..target.clone()
                };
                &resolved
            }
            CompactSeat::Refused => return Ok(Scheduled::NoMarker),
        };
        let confirmed_attempt = match current_attempt(&self.pool, target.session_id).await? {
            Some((attempt, true)) => Some(attempt),
            Some((_, false)) => return Ok(Scheduled::NoMarker),
            None => None,
        };
        if target.session_id != hook_session && confirmed_attempt.is_none() {
            return Ok(Scheduled::NoMarker);
        }
        if let (Some(current), Some(expected)) = (confirmed_attempt.as_deref(), attempt_id)
            && current != expected
        {
            return Ok(Scheduled::NoMarker);
        }
        // A staged watcher already holds the receipt. Replaying its boundary
        // could notify a newer waiter on the same terminal.
        if attempt_id.is_none() && self.boundary.notify(target, proof).await.is_err() {
            tracing::warn!(session_id = %target.session_id, "compact boundary notification failed");
        }
        let attempt_id = attempt_id.or(confirmed_attempt.as_deref());
        let marker = match attempt_id {
            Some(attempt_id) => {
                take_marker_for_attempt(
                    &self.pool,
                    target.scope,
                    target.session_id,
                    (target.source.as_str(), &target.external_id),
                    proof,
                    now,
                    attempt_id,
                )
                .await
            }
            None => {
                take_marker(
                    &self.pool,
                    target.scope,
                    target.session_id,
                    target.source.as_str(),
                    &target.external_id,
                    proof,
                    now,
                )
                .await
            }
        }
        .map_err(ContinuationError::Storage)?;
        let Some(marker) = marker else {
            return Ok(Scheduled::NoMarker);
        };

        let delivery = self
            .delivery
            .bind_job(target, confirmed_attempt.as_deref())
            .await
            .unwrap_or_else(|| Arc::clone(&self.delivery));
        let pane = delivery
            .acknowledge_command(target, compact_text(&target.source))
            .await;
        if !matches!(pane, Ok(true)) {
            restore_marker(&self.pool, target.scope, &marker)
                .await
                .map_err(ContinuationError::Storage)?;
            return pane.map(|_| Scheduled::NoMarker);
        }

        let marker = Arc::new(marker);
        let job = ContinuationJob {
            pool: self.pool.clone(),
            mailbox: self.mailbox.clone(),
            delivery,
            target: target.clone(),
            marker: marker.clone(),
            confirmed_attempt,
        };
        if let Err(error) = self.scheduler.enqueue(job) {
            restore_marker(&self.pool, target.scope, &marker)
                .await
                .map_err(ContinuationError::Storage)?;
            return Err(error);
        }
        Ok(Scheduled::Accepted)
    }
}

impl ContinuationJob {
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) -> Effect<()> {
        if let Some(attempt) = self.confirmed_attempt.as_deref() {
            match current_attempt(&self.pool, self.target.session_id).await {
                Ok(Some((current, true))) if current == attempt => {}
                Ok(Some((current, false))) if current == attempt => {
                    return restore_marker(&self.pool, self.target.scope, &self.marker)
                        .await
                        .map_err(ContinuationError::Storage);
                }
                Ok(_) => return Ok(()),
                Err(error) => {
                    restore_marker(&self.pool, self.target.scope, &self.marker)
                        .await
                        .map_err(ContinuationError::Storage)?;
                    return Err(error);
                }
            }
        }
        let is_agy = self.target.source == SessionSource::Agy;
        let prompt = if is_agy {
            AGY_PROMPT
        } else {
            self.marker
                .payload
                .get("prompt")
                .and_then(Value::as_str)
                .filter(|prompt| !prompt.trim().is_empty())
                .unwrap_or(DEFAULT_PROMPT)
        };
        let mut started = false;
        let outcome = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopping| *stopping) => None,
            outcome = async {
                started = true;
                self.delivery.submit(&self.target, prompt).await
            } => Some(outcome),
        };
        if !started || matches!(outcome, Some(Ok(TypedDelivery::Deferred))) {
            return restore_marker(&self.pool, self.target.scope, &self.marker)
                .await
                .map_err(ContinuationError::Storage);
        }
        if matches!(outcome, Some(Ok(TypedDelivery::ConfirmedBeforeAgent))) {
            if let Some(attempt) = self.confirmed_attempt.as_deref() {
                complete_compact_continuation(&self.pool, self.target.session_id, attempt)
                    .await
                    .map_err(ContinuationError::Storage)?;
            }
            return Ok(());
        }
        if is_agy && !matches!(outcome, Some(Ok(TypedDelivery::NotSent))) {
            return Ok(());
        }

        // An unconfirmed send may already have typed the prompt. Queue a
        // durable fallback once and leave the taken marker consumed.
        let attempt = self
            .marker
            .payload
            .get("attempt_id")
            .and_then(Value::as_str);
        let queued = self
            .mailbox
            .write_handoff_continuation(
                HandoffContinuationTarget {
                    session_id: self.target.session_id,
                    machine_id: self.target.scope.machine_id,
                    project_id: self.target.scope.project_id,
                    source: self.target.source.as_str(),
                    external_id: &self.target.external_id,
                },
                prompt,
                attempt,
            )
            .await
            .map_err(ContinuationError::Mailbox)?;
        if queued.is_none() {
            tracing::warn!(session_id = %self.target.session_id, "compact continuation fallback target left its settled scope");
        }
        Ok(())
    }
}

pub(super) async fn current_attempt(pool: &Pool, receiver: Uuid) -> Effect<Option<(String, bool)>> {
    pool.read_snapshot(async |tx| {
        let Some((_, attempt)) = confirmed_compact_wait(tx, receiver).await? else {
            return Ok(None);
        };
        let awaiting_handoff = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND status = 'awaiting_handoff'",
                &[&receiver],
            )
            .await?
            .is_some();
        Ok(Some((attempt, awaiting_handoff)))
    })
    .await
    .map_err(ContinuationError::Storage)
}

macro_rules! guided_compact {
    ($command:literal) => {
        concat!(
            $command,
            " Gobby saved a structured handoff. Skip the recap. Keep only essential ",
            "user instructions, active holds and unsaved state. If the handoff is unavailable, ",
            "stay paused."
        )
    };
}

pub(crate) const CLAUDE_COMPACT: &str = guided_compact!("/compact");
pub(crate) const DROID_COMPRESS: &str = guided_compact!("/compress");

pub(crate) fn compact_text(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::Claude => CLAUDE_COMPACT,
        SessionSource::Droid => DROID_COMPRESS,
        _ => "/compact",
    }
}

#[cfg(test)]
mod tests;
