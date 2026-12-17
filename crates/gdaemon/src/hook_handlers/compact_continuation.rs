//! Dormant owner for the continuation of a confirmed set_handoff compact.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::messaging::mailbox::Mailbox;
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_sessions::{compact_continuation::SameTerminal, hook_rows::HookMutationScope};
use gobby_workflows::event::SessionSource;
use tokio::sync::watch;
use uuid::Uuid;

/// Construct from the settled SessionStart row and trusted start source.
#[derive(Clone)]
pub struct Target {
    pub session_id: Uuid,
    pub scope: HookMutationScope,
    pub source: SessionSource,
    pub compact: bool,
}

#[derive(Debug)]
pub enum ContinuationError {
    Unavailable(&'static str),
    Storage(String),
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
}

pub trait Delivery: Send + Sync {
    /// Check for a live target pane and acknowledge only the matching daemon
    /// command. Return false when there is no live pane.
    fn acknowledge_command<'a>(
        &'a self,
        target: &'a Target,
        command: &'static str,
    ) -> BoxFut<'a, Effect<bool>>;

    /// A terminal write receipt alone does not confirm delivery. Only the
    /// continuation's own BEFORE_AGENT can yield `ConfirmedBeforeAgent`.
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
    _pool: Arc<Pool>,
    _mailbox: Arc<Mailbox>,
    _boundary: Arc<dyn BoundaryWaiter>,
    _delivery: Arc<dyn Delivery>,
    _scheduler: Arc<dyn Scheduler>,
}

pub struct ContinuationJob {
    _private: (),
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
            _pool: pool,
            _mailbox: mailbox,
            _boundary: boundary,
            _delivery: delivery,
            _scheduler: scheduler,
        }
    }

    pub async fn schedule(
        &self,
        _target: &Target,
        _proof: Option<&dyn SameTerminal>,
        _now: DateTime<Utc>,
    ) -> Effect<Scheduled> {
        Ok(Scheduled::NoMarker)
    }
}

impl ContinuationJob {
    pub async fn run(self, _shutdown: watch::Receiver<bool>) -> Effect<()> {
        Err(ContinuationError::Unavailable("delivery"))
    }
}

#[cfg(test)]
mod tests;
