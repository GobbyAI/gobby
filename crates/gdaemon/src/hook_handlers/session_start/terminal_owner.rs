use gobby_core::process_identity::ProcessBirthIdentity;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::context_reuse::Candidate;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::admission::StartRow;

pub mod native;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalBindAttempt {
    Initial,
    RetryAfterExpiry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalBindOutcome {
    Bound,
    HeldByAnother,
    NoCandidate,
}

/// The supplier must verify that this live local CLI process belongs to the
/// admitted hook caller. These values must not come from the hook payload.
pub struct LocalCliProof {
    pub pid: u32,
    pub birth: ProcessBirthIdentity,
}

pub struct ProcessObservation {
    pub birth: ProcessBirthIdentity,
    pub tty: Option<String>,
}

/// The store owns the transaction with the final freshness and scope checks.
pub trait TerminalStore: Send + Sync {
    fn observe(&self, pid: u32) -> Option<ProcessObservation>;

    fn bind_verified<'a>(
        &'a self,
        row: &'a StartRow,
        terminal: Uuid,
        proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>>;

    fn clear_refused<'a>(
        &'a self,
        row: &'a StartRow,
        candidate: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn scan<'a>(
        &'a self,
        row: &'a StartRow,
        limit: u32,
    ) -> BoxFut<'a, Result<Vec<Candidate>, HandlerError>>;

    fn expire_if_reused<'a>(
        &'a self,
        row: &'a StartRow,
        candidate: Candidate,
        terminal: Option<Uuid>,
        proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn record_bound_submit<'a>(&'a self, row: &'a StartRow)
    -> BoxFut<'a, Result<(), HandlerError>>;
}

pub struct TerminalOwner<S> {
    _store: S,
    _proof: Option<LocalCliProof>,
}

impl<S: TerminalStore> TerminalOwner<S> {
    pub fn new(store: S, proof: Option<LocalCliProof>) -> Self {
        Self {
            _store: store,
            _proof: proof,
        }
    }

    pub fn bind<'a>(
        &'a self,
        _row: &'a StartRow,
        _current: Option<&'a Map<String, Value>>,
        _attempt: TerminalBindAttempt,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(async { Ok(TerminalBindOutcome::NoCandidate) })
    }

    pub fn expire_stale<'a>(
        &'a self,
        _row: &'a StartRow,
        _current: Option<&'a Map<String, Value>>,
        _initial: TerminalBindOutcome,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    pub fn record_clear_submit<'a>(
        &'a self,
        _row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
