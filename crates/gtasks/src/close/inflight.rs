//! The close-only per-task mutex. A close claims its task here for the whole close, the
//! evaluation awaits included, so a second close of the same task refuses at once instead of
//! evaluating again. It serializes closes only: no other writer waits on it, and correctness
//! comes from the close's final locked recapture, never from this claim.
//!
//! The registry holds one entry per close in flight and nothing else. A claim leaves it when
//! the close returns, is cancelled, or unwinds from a panic, because the claim's `Drop` removes
//! the entry, so the registry has no other bound to keep.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use uuid::Uuid;

/// One close's key: the pool it writes through and the task's canonical id. Two pools reach
/// two databases (each test builds its own), so the same task id under two pools is two keys.
type Key = (usize, Uuid);

/// The process's closes in flight.
pub(super) static CLOSING: Inflight = Inflight::new();

pub(super) struct Inflight(Mutex<BTreeSet<Key>>);

impl Inflight {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(BTreeSet::new()))
    }

    /// Claims `task` for one close through the pool identified by `pool`, or `None` when a
    /// close of it is already in flight there. `pool` is the address of the one `Pool` value
    /// every handle (`&Pool`, `Arc<Pool>`) shares; `Pool` is not `Clone`.
    pub(super) fn claim(&self, pool: usize, task: Uuid) -> Option<Claim<'_>> {
        let key = (pool, task);
        if !self.entries().insert(key) {
            return None;
        }
        Some(Claim {
            registry: self,
            key,
        })
    }

    /// The lock is only ever held for one set operation, which cannot panic midway, so a
    /// poisoned lock still guards a consistent set.
    fn entries(&self) -> MutexGuard<'_, BTreeSet<Key>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries().len()
    }
}

/// A claimed task. Dropping it, on any path, releases the task for the next close.
pub(super) struct Claim<'a> {
    registry: &'a Inflight,
    key: Key,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.registry.entries().remove(&self.key);
    }
}

#[cfg(test)]
mod tests;
