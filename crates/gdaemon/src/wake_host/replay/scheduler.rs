//! Admission and cancellation for one replay lane per recipient.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::future::{AbortHandle, AbortRegistration};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::FenceCapture;
use tokio::sync::Notify;
use uuid::Uuid;

// The Python coordinator's bound for cancelling and settling running replays.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(super) enum Intent {
    Startup,
    Retry,
    Turn { status: String, at: DateTime<Utc> },
    Notice { id: Uuid, at: DateTime<Utc> },
}

impl Intent {
    fn at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Turn { at, .. } | Self::Notice { at, .. } => Some(*at),
            Self::Startup | Self::Retry => None,
        }
    }
}

enum Gate {
    Pending(BTreeSet<Uuid>),
    Open(FenceCapture),
    Closed,
}

struct Active {
    abort: AbortHandle,
    repeat: Option<Intent>,
    ready: Arc<Notify>,
}

struct State {
    gate: Gate,
    running: HashMap<Uuid, Active>,
}

pub(super) struct Scheduler {
    state: Mutex<State>,
    drained: Notify,
}

impl Scheduler {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                gate: Gate::Pending(BTreeSet::new()),
                running: HashMap::new(),
            }),
            drained: Notify::new(),
        }
    }

    pub(super) fn open(&self, fence: FenceCapture, stored: Vec<Uuid>) -> BTreeSet<Uuid> {
        let mut state = self.state();
        let Gate::Pending(pending) = &mut state.gate else {
            return BTreeSet::new();
        };
        let mut recipients = std::mem::take(pending);
        recipients.extend(stored);
        state.gate = Gate::Open(fence);
        recipients
    }

    pub(super) fn admit(
        self: &Arc<Self>,
        session: Uuid,
        intent: &Intent,
    ) -> Option<(FenceCapture, AbortRegistration, Running)> {
        let mut state = self.state();
        let fence = match &mut state.gate {
            Gate::Open(fence) => fence.clone(),
            Gate::Pending(pending) => {
                pending.insert(session);
                return None;
            }
            Gate::Closed => return None,
        };
        if let Some(active) = state.running.get_mut(&session) {
            let previous = active.repeat.as_ref().and_then(Intent::at);
            if intent.at() >= previous {
                active.repeat = Some(intent.clone());
                active.ready.notify_one();
            }
            return None;
        }
        let (abort, cancellation) = AbortHandle::new_pair();
        let ready = Arc::new(Notify::new());
        state.running.insert(
            session,
            Active {
                abort,
                repeat: None,
                ready: Arc::clone(&ready),
            },
        );
        Some((
            fence,
            cancellation,
            Running {
                scheduler: Arc::clone(self),
                session,
                active: true,
                ready,
            },
        ))
    }

    pub(super) async fn quiesce(&self, close: bool) -> Result<(), DomainError> {
        {
            let mut state = self.state();
            if close {
                state.gate = Gate::Closed;
            } else if matches!(state.gate, Gate::Open(_)) {
                state.gate = Gate::Pending(BTreeSet::new());
            }
            for active in state.running.values() {
                active.abort.abort();
            }
        }
        tokio::time::timeout(SHUTDOWN_BOUND, async {
            loop {
                let drained = self.drained.notified();
                tokio::pin!(drained);
                drained.as_mut().enable();
                if self.state().running.is_empty() {
                    return;
                }
                drained.await;
            }
        })
        .await
        .map_err(DomainError::internal)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) struct Running {
    scheduler: Arc<Scheduler>,
    session: Uuid,
    active: bool,
    ready: Arc<Notify>,
}

impl Running {
    pub(super) async fn follow_up_ready(&self) {
        while !self
            .scheduler
            .state()
            .running
            .get(&self.session)
            .is_some_and(|active| active.repeat.is_some())
        {
            self.ready.notified().await;
        }
    }

    pub(super) fn next(&mut self) -> Option<Intent> {
        let mut state = self.scheduler.state();
        if matches!(state.gate, Gate::Open(_))
            && let Some(active) = state.running.get_mut(&self.session)
            && let Some(repeat) = active.repeat.take()
        {
            return Some(repeat);
        }
        // Release atomically with observing that no follow-up is owed.
        state.running.remove(&self.session);
        self.active = false;
        drop(state);
        self.scheduler.drained.notify_waiters();
        None
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.active {
            self.scheduler.state().running.remove(&self.session);
            self.scheduler.drained.notify_waiters();
        }
    }
}
