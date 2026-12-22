use gobby_core::process_identity::ProcessBirthIdentity;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::context_reuse::{Candidate, SCAN_LIMIT};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::admission::{StartRow, StartRowKind};
use super::materialize::native::{
    StartTerminalEffects, TerminalBindAttempt as LifecycleAttempt,
    TerminalBindOutcome as LifecycleOutcome,
};
use super::materialize::{LifecycleRow, RowAdmission};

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
#[derive(Clone)]
pub struct LocalCliProof {
    pub pid: u32,
    pub birth: ProcessBirthIdentity,
}

impl LocalCliProof {
    pub(crate) async fn from_verified_peer(
        peer: &gobby_core::admission::VerifiedSocketPeer,
    ) -> Option<Self> {
        use crate::front_door::peer_identity::{ProcessTable, SystemTable};
        use gobby_core::{admission::PeerClaimant, process_identity::process_birth_identity};

        let PeerClaimant::Cli { cli_pid, start, .. } = *peer.claimant()? else {
            return None;
        };
        tokio::task::spawn_blocking(move || {
            if SystemTable.start(cli_pid)? != start {
                return None;
            }
            let birth = process_birth_identity(cli_pid)?;
            (SystemTable.start(cli_pid)? == start).then_some(Self {
                pid: cli_pid,
                birth,
            })
        })
        .await
        .ok()
        .flatten()
    }
}

impl From<TerminalBindOutcome> for LifecycleOutcome {
    fn from(outcome: TerminalBindOutcome) -> Self {
        match outcome {
            TerminalBindOutcome::Bound => Self::Bound,
            TerminalBindOutcome::HeldByAnother => Self::HeldByAnother,
            TerminalBindOutcome::NoCandidate => Self::NoCandidate,
        }
    }
}

impl From<LifecycleOutcome> for TerminalBindOutcome {
    fn from(outcome: LifecycleOutcome) -> Self {
        match outcome {
            LifecycleOutcome::Bound => Self::Bound,
            LifecycleOutcome::HeldByAnother => Self::HeldByAnother,
            LifecycleOutcome::NoCandidate => Self::NoCandidate,
        }
    }
}

impl<S: TerminalStore> StartTerminalEffects for TerminalOwner<S> {
    fn bind<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        attempt: LifecycleAttempt,
    ) -> BoxFut<'a, Result<LifecycleOutcome, HandlerError>> {
        let attempt = match attempt {
            LifecycleAttempt::Initial => TerminalBindAttempt::Initial,
            LifecycleAttempt::RetryAfterExpiry => TerminalBindAttempt::RetryAfterExpiry,
        };
        Box::pin(async move {
            self.bind_as(&row.identity, current, attempt, row.admission)
                .await
                .map(Into::into)
        })
    }

    fn expire_stale<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        initial: LifecycleOutcome,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.expire_stale(&row.identity, current, initial.into())
    }

    fn record_clear_submit<'a>(
        &'a self,
        row: &'a LifecycleRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.record_clear_submit(&row.identity)
    }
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

    /// [`Self::bind_verified`] for the start's own row that materialize accepted already
    /// expired: the store rechecks `expired` under the row lock and keeps every other check.
    /// A store without that recheck refuses.
    fn bind_verified_expired<'a>(
        &'a self,
        _row: &'a StartRow,
        _terminal: Uuid,
        _proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(async { Ok(TerminalBindOutcome::NoCandidate) })
    }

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
    store: S,
    proof: Option<LocalCliProof>,
}

impl<S: TerminalStore> TerminalOwner<S> {
    pub fn new(store: S, proof: Option<LocalCliProof>) -> Self {
        Self { store, proof }
    }

    pub fn bind<'a>(
        &'a self,
        row: &'a StartRow,
        current: Option<&'a Map<String, Value>>,
        attempt: TerminalBindAttempt,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        self.bind_as(row, current, attempt, RowAdmission::Live)
    }

    fn bind_as<'a>(
        &'a self,
        row: &'a StartRow,
        current: Option<&'a Map<String, Value>>,
        _attempt: TerminalBindAttempt,
        admission: RowAdmission,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(async move {
            let Some(current) = current.filter(|_| row.kind == StartRowKind::Terminal) else {
                return Ok(TerminalBindOutcome::NoCandidate);
            };
            let Some(candidate) = current.get("gobby_terminal_id") else {
                return Ok(TerminalBindOutcome::NoCandidate);
            };
            let terminal = candidate.as_str().and_then(|value| value.parse().ok());
            let outcome = if let Some(terminal) = terminal
                && let Some(proof) = self.live_proof()
                && current.get("parent_pid").and_then(Value::as_u64) == Some(u64::from(proof.pid))
            {
                match admission {
                    RowAdmission::Live => self.store.bind_verified(row, terminal, proof).await?,
                    RowAdmission::OwnExpired => {
                        self.store
                            .bind_verified_expired(row, terminal, proof)
                            .await?
                    }
                }
            } else {
                TerminalBindOutcome::NoCandidate
            };
            if outcome == TerminalBindOutcome::NoCandidate {
                self.store.clear_refused(row, candidate).await?;
            }
            Ok(outcome)
        })
    }

    pub fn expire_stale<'a>(
        &'a self,
        row: &'a StartRow,
        current: Option<&'a Map<String, Value>>,
        initial: TerminalBindOutcome,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let Some(proof) = self
                .live_proof()
                .filter(|_| row.kind == StartRowKind::Terminal)
            else {
                return Ok(());
            };
            let terminal = current
                .filter(|_| initial != TerminalBindOutcome::NoCandidate)
                .and_then(|context| context.get("gobby_terminal_id"))
                .and_then(Value::as_str)
                .and_then(|id| id.parse().ok());
            let candidates = match self.store.scan(row, SCAN_LIMIT).await {
                Ok(candidates) => candidates,
                Err(error) => {
                    tracing::warn!(target: "gobby.hooks", session = %row.id, %error, "failed to scan reused terminal contexts");
                    return Ok(());
                }
            };
            for candidate in candidates {
                if let Err(error) = self
                    .store
                    .expire_if_reused(row, candidate, terminal, proof)
                    .await
                {
                    tracing::warn!(target: "gobby.hooks", session = %row.id, stale_session = %candidate.id, %error, "failed to expire reused terminal context");
                }
            }
            Ok(())
        })
    }

    pub fn record_clear_submit<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if row.kind == StartRowKind::Terminal {
                self.store.record_bound_submit(row).await?;
            }
            Ok(())
        })
    }

    fn live_proof(&self) -> Option<&LocalCliProof> {
        self.proof.as_ref().filter(|proof| {
            self.store
                .observe(proof.pid)
                .is_some_and(|current| current.birth == proof.birth)
        })
    }
}

#[cfg(test)]
mod tests;
