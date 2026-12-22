//! The process-local registry for staged compact boundary confirmation.

use std::{collections::HashMap, future::Future, sync::Arc};

use gobby_sessions::handoff_dispatch::DeliveryClaim;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalProcess {
    pub terminal_id: Uuid,
    pub pid: u32,
    pub started_at: f64,
}

#[derive(Clone, Debug)]
pub struct BoundaryBinding {
    pub session_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Option<Uuid>,
    pub source: String,
    pub external_id: String,
    pub process: Option<TerminalProcess>,
}

impl BoundaryBinding {
    fn matches_boundary(&self, reported: &Self) -> bool {
        self.session_id == reported.session_id
            || (self.machine_id == reported.machine_id
                && self.process.as_ref().is_some_and(|process| {
                    !process.terminal_id.is_nil()
                        && process.pid > 0
                        && process.started_at.is_finite()
                        && process.started_at > 0.0
                        && Some(process) == reported.process.as_ref()
                }))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unregister {
    Missing,
    Unconfirmed,
    Confirmed,
}

struct Waiter {
    binding: BoundaryBinding,
    claim: Arc<DeliveryClaim>,
    submitted: bool,
    confirmed: Option<Uuid>,
    notify: Option<oneshot::Sender<Uuid>>,
}

impl Waiter {
    fn owns(&self, claim: &DeliveryClaim) -> bool {
        self.claim.handoff_id == claim.handoff_id
            && self.claim.attempt_id == claim.attempt_id
            && self.claim.dispatch_owner == claim.dispatch_owner
            && self.claim.dispatch_started_at == claim.dispatch_started_at
    }

    async fn receive<E, F>(
        &mut self,
        continuation: Uuid,
        record: impl FnOnce(Arc<DeliveryClaim>, Uuid) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<bool, E>>,
    {
        if let Some(confirmed) = self.confirmed {
            return Ok(confirmed == continuation);
        }
        if !record(self.claim.clone(), continuation).await? {
            return Ok(false);
        }
        self.confirmed = Some(continuation);
        if let Some(notify) = self.notify.take() {
            let _ = notify.send(continuation);
        }
        Ok(true)
    }
}

#[derive(Default)]
pub struct BoundaryRegistry {
    waiters: Mutex<HashMap<Uuid, Waiter>>,
}

impl BoundaryRegistry {
    pub async fn register(
        &self,
        binding: BoundaryBinding,
        claim: Arc<DeliveryClaim>,
    ) -> Option<oneshot::Receiver<Uuid>> {
        if binding.session_id != claim.session_id {
            return None;
        }
        let mut waiters = self.waiters.lock().await;
        let std::collections::hash_map::Entry::Vacant(entry) = waiters.entry(binding.session_id)
        else {
            return None;
        };
        let (notify, confirmation) = oneshot::channel();
        entry.insert(Waiter {
            binding,
            claim,
            submitted: false,
            confirmed: None,
            notify: Some(notify),
        });
        Some(confirmation)
    }

    pub async fn arm(&self, claim: &DeliveryClaim) -> bool {
        let mut waiters = self.waiters.lock().await;
        let Some(waiter) = waiters
            .get_mut(&claim.session_id)
            .filter(|waiter| waiter.owns(claim))
        else {
            return false;
        };
        waiter.submitted = true;
        true
    }

    pub async fn has_submitted(&self, session_id: Uuid) -> bool {
        self.waiters
            .lock()
            .await
            .get(&session_id)
            .is_some_and(|waiter| waiter.submitted)
    }

    pub async fn unregister(&self, claim: &DeliveryClaim) -> Unregister {
        let mut waiters = self.waiters.lock().await;
        let std::collections::hash_map::Entry::Occupied(entry) = waiters.entry(claim.session_id)
        else {
            return Unregister::Missing;
        };
        if !entry.get().owns(claim) {
            return Unregister::Missing;
        }
        if entry.remove().confirmed.is_some() {
            Unregister::Confirmed
        } else {
            Unregister::Unconfirmed
        }
    }

    /// Match a real provider hook to exactly one waiter. Keep registry ownership
    /// through the durable receipt so timeout cannot unregister the winner first.
    pub async fn notify<E, F>(
        &self,
        binding: &BoundaryBinding,
        record: impl FnOnce(Arc<DeliveryClaim>, Uuid) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<bool, E>>,
    {
        let mut waiters = self.waiters.lock().await;
        let mut matches = waiters.values_mut().filter(|waiter| {
            waiter.submitted
                && waiter.binding.source != "agy"
                && waiter.binding.matches_boundary(binding)
        });
        let Some(waiter) = matches.next() else {
            return Ok(false);
        };
        if matches.next().is_some() {
            return Ok(false);
        }
        waiter.receive(binding.session_id, record).await
    }

    /// An observer started for this attempt can confirm only its own waiter.
    pub async fn confirm_observed<E, F>(
        &self,
        claim: &DeliveryClaim,
        record: impl FnOnce(Arc<DeliveryClaim>, Uuid) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<bool, E>>,
    {
        let mut waiters = self.waiters.lock().await;
        let Some(waiter) = waiters
            .get_mut(&claim.session_id)
            .filter(|waiter| waiter.submitted && waiter.owns(claim))
        else {
            return Ok(false);
        };
        waiter.receive(claim.session_id, record).await
    }
}

#[cfg(test)]
#[path = "boundary_tests.rs"]
mod tests;
