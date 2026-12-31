//! The queue of each session's hooks before the adapter.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_workflows::engine::driver::AdmissionRelease;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::LOG;

/// A holder older than this many adapter timeouts is abandoned (`ADMISSION_ABANDON_TIMEOUTS`).
const ABANDON_TIMEOUTS: u32 = 2;

/// Per-session admission: a session's hooks take the adapter one at a time. The daemon
/// shares one table between this door and the gateway's rule pass, so one CLI session has
/// one FIFO across both.
///
/// A slot is held by a hook's rule pass and by a gateway policy pass. Nothing that runs
/// inside a hook's rule pass may send a same-session call through the gateway's policy:
/// it would wait on its own session's slot until its deadline. The rule pass's inline MCP
/// calls dispatch below that policy and take no slot (security ruling R23319-C6V3, I1); the
/// chunk that binds them carries the row proving an inline call takes no slot and makes no
/// gateway call.
#[derive(Default)]
pub struct SessionAdmission {
    state: Mutex<Sessions>,
}

#[derive(Default)]
struct Sessions {
    next_generation: u64,
    by_id: HashMap<String, Session>,
}

#[derive(Default)]
struct Session {
    holder: Option<Holder>,
    /// The abandoned worker still running, if any. While one runs the current holder is
    /// never abandoned, so one session cannot take every worker.
    abandoned: Option<u64>,
    waiters: VecDeque<Arc<Waiter>>,
}

impl Session {
    fn is_idle(&self) -> bool {
        self.holder.is_none() && self.abandoned.is_none() && self.waiters.is_empty()
    }

    fn wake_next(&mut self, now: Instant) {
        if self.holder.is_some() {
            return;
        }
        while self
            .waiters
            .front()
            .is_some_and(|head| head.deadline <= now)
        {
            self.waiters.pop_front();
        }
        if let Some(head) = self.waiters.front() {
            head.ready.notify_one();
        }
    }
}

struct Waiter {
    deadline: Instant,
    ready: Notify,
}

/// Owns a queue entry even if the request is dropped after notification.
struct Waiting<'a> {
    admission: &'a SessionAdmission,
    session: &'a str,
    waiter: Option<Arc<Waiter>>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some(waiter) = &self.waiter else {
            return;
        };
        let mut sessions = self
            .admission
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = sessions.by_id.get_mut(self.session) else {
            return;
        };
        let was_head = entry
            .waiters
            .front()
            .is_some_and(|head| Arc::ptr_eq(head, waiter));
        entry.waiters.retain(|queued| !Arc::ptr_eq(queued, waiter));
        if was_head {
            entry.wake_next(Instant::now());
        }
        if entry.is_idle() {
            sessions.by_id.remove(self.session);
        }
    }
}

struct Holder {
    generation: u64,
    abandon_at: Instant,
    operation: &'static str,
    acquired_at: Instant,
}

/// A session's admission, held until it is dropped: by a hook's worker until its adapter run
/// returns, or by a gateway policy pass until it answers.
pub struct SessionSlot {
    admission: Arc<SessionAdmission>,
    session: String,
    generation: u64,
}

/// The admission handle a delivery carries: the rule pass's early release of its session's
/// slot. It frees the slot only while this delivery still holds it, so a second release, or
/// the worker's end after an early release, gives up nothing. A delivery with no session
/// holds no slot and releases nothing.
pub(super) struct AdmissionHandle(Option<(Arc<SessionAdmission>, String, u64)>);

impl AdmissionHandle {
    pub(super) fn of(slot: Option<&SessionSlot>) -> Self {
        Self(slot.map(|slot| {
            (
                Arc::clone(&slot.admission),
                slot.session.clone(),
                slot.generation,
            )
        }))
    }
}

impl AdmissionRelease for AdmissionHandle {
    fn release(&mut self) {
        let Some((admission, session, generation)) = self.0.take() else {
            return;
        };
        admission.release_slot(&session, generation, false);
    }
}

/// A timed-out admission and the holder observed when that cutoff was handled.
#[derive(Debug)]
pub struct AdmissionCutoff {
    holder: Option<(&'static str, u128)>,
}

impl AdmissionCutoff {
    fn capture(sessions: &Sessions, session: &str, deadline: Instant) -> Self {
        let holder = sessions
            .by_id
            .get(session)
            .and_then(|entry| entry.holder.as_ref())
            .filter(|holder| holder.acquired_at < deadline)
            .map(|holder| {
                let held_ms = deadline.duration_since(holder.acquired_at).as_millis();
                (holder.operation, held_ms)
            });
        Self { holder }
    }

    /// The holder's static operation name and milliseconds held at the deadline.
    pub fn holder_operation_and_age(&self) -> Option<(&'static str, u128)> {
        self.holder
    }
}

impl SessionAdmission {
    /// Waits for the session's slot until `deadline`. A holder older than two timeouts is
    /// abandoned when a hook arrives or is woken, never at its abandon time, so a hook
    /// queued behind it times out on its own deadline.
    ///
    /// Every spelling of one session UUID shares that session's queue, because callers pass the
    /// id as they received it (the door its header, the gateway its call context); text that is
    /// not a UUID keys its queue as written.
    pub async fn acquire(
        self: &Arc<Self>,
        session: &str,
        timeout: Duration,
        deadline: Instant,
    ) -> Option<SessionSlot> {
        self.acquire_for(session, timeout, deadline, "hook")
            .await
            .ok()
    }

    /// Acquires a slot for a static operation or returns the cutoff report.
    pub async fn acquire_for(
        self: &Arc<Self>,
        session: &str,
        timeout: Duration,
        deadline: Instant,
        operation: &'static str,
    ) -> Result<SessionSlot, AdmissionCutoff> {
        let key =
            uuid::Uuid::parse_str(session).map_or_else(|_| session.to_owned(), |id| id.to_string());
        let session = key.as_str();
        let mut waiting = Waiting {
            admission: self,
            session,
            waiter: None,
        };
        loop {
            let waiter = {
                let mut sessions = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let generation = sessions.next_generation;
                let now = Instant::now();
                if now >= deadline {
                    return Err(AdmissionCutoff::capture(&sessions, session, deadline));
                }
                let entry = sessions.by_id.entry(session.to_owned()).or_default();
                if let Some(holder) = &entry.holder
                    && entry.abandoned.is_none()
                    && now >= holder.abandon_at
                {
                    tracing::error!(target: LOG, "abandoned wedged hook adapter worker");
                    entry.abandoned = Some(holder.generation);
                    entry.holder = None;
                }
                entry.wake_next(now);
                let first = match (entry.waiters.front(), &waiting.waiter) {
                    (None, None) => true,
                    (Some(head), Some(waiter)) => Arc::ptr_eq(head, waiter),
                    _ => false,
                };
                if entry.holder.is_none() && first {
                    if waiting.waiter.take().is_some() {
                        entry.waiters.pop_front();
                    }
                    entry.holder = Some(Holder {
                        generation,
                        abandon_at: now + timeout * ABANDON_TIMEOUTS,
                        operation,
                        acquired_at: now,
                    });
                    sessions.next_generation += 1;
                    return Ok(SessionSlot {
                        admission: Arc::clone(self),
                        session: session.to_owned(),
                        generation,
                    });
                }
                Arc::clone(waiting.waiter.get_or_insert_with(|| {
                    let waiter = Arc::new(Waiter {
                        deadline,
                        ready: Notify::new(),
                    });
                    entry.waiters.push_back(Arc::clone(&waiter));
                    waiter
                }))
            };
            if tokio::time::timeout_at(deadline, waiter.ready.notified())
                .await
                .is_err()
            {
                let sessions = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                return Err(AdmissionCutoff::capture(&sessions, session, deadline));
            }
        }
    }

    fn release_slot(&self, session: &str, generation: u64, worker_exited: bool) {
        let mut sessions = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = sessions.by_id.get_mut(session) else {
            return;
        };
        if entry
            .holder
            .as_ref()
            .is_some_and(|holder| holder.generation == generation)
        {
            entry.holder = None;
            entry.wake_next(Instant::now());
        } else if worker_exited && entry.abandoned == Some(generation) {
            entry.abandoned = None;
        }
        if entry.is_idle() {
            sessions.by_id.remove(session);
        }
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.admission
            .release_slot(&self.session, self.generation, true);
    }
}
