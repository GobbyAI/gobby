//! The platform calls in progress under one lease, and how the end of the lease reaches them
//! (`outbound.py` `OutboundDelivery.stop`).

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::{Duration, Instant, timeout_at};
use uuid::Uuid;

/// How long the end of a lost lease waits for its calls to notice it.
const LOST_LIMIT: Duration = Duration::from_millis(250);

/// How a lease ends for the sends accepted under it.
#[derive(Clone, Copy, Debug)]
pub enum SendEnd {
    /// The lease is lost: nothing more is sent or written.
    Lost,
    /// Accepted sends may end by `cut`; the others are stored as uncertain by `record`.
    Drain { cut: Instant, record: Instant },
}

/// Why an accepted call was interrupted, or a new one refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::comms_activation) enum Interrupted {
    /// The daemon gives the lease up; what it still held may be recorded.
    Ending,
    /// The lease is lost; another daemon may own the record.
    Lost,
}

/// Later phases replace earlier ones until the next lease opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    #[default]
    Open,
    Draining,
    Cut,
    Lost,
}

#[derive(Default)]
struct State {
    phase: Phase,
    /// Counts the leases, so a call left over from an earlier one never goes on under the next.
    lease: u64,
    /// The accepted calls, with the task of those that have their own.
    live: HashMap<Uuid, Option<AbortHandle>>,
}

/// The accepted calls of the current lease.
#[derive(Clone, Default)]
pub(in crate::comms_activation) struct Sends(Arc<watch::Sender<State>>);

impl Sends {
    pub(super) fn open(&self) {
        self.0.send_modify(|state| {
            state.phase = Phase::Open;
            state.lease += 1;
        });
    }

    pub(super) fn is_open(&self) -> bool {
        self.0.borrow().phase == Phase::Open
    }

    /// Counts a call until the answer is dropped. Refused once the end has begun.
    pub(in crate::comms_activation) fn accept(&self, id: Uuid) -> Result<Live, Interrupted> {
        let mut accepted = Err(Interrupted::Ending);
        self.0.send_if_modified(|state| {
            accepted = match state.phase {
                Phase::Open => {
                    state.live.insert(id, None);
                    Ok(state.lease)
                }
                Phase::Draining | Phase::Cut => Err(Interrupted::Ending),
                Phase::Lost => Err(Interrupted::Lost),
            };
            false
        });
        accepted.map(|lease| Live {
            sends: self.clone(),
            lease,
            id,
        })
    }

    /// Names the task of an accepted call, for an end that it does not notice.
    pub(super) fn track(&self, id: Uuid, task: AbortHandle) {
        self.0.send_if_modified(|state| {
            if let Some(live) = state.live.get_mut(&id) {
                *live = Some(task);
            }
            false
        });
    }

    pub(super) async fn close(&self, end: SendEnd) {
        let settled = match end {
            SendEnd::Lost => {
                self.enter(Phase::Lost);
                self.settled(Instant::now() + LOST_LIMIT).await
            }
            SendEnd::Drain { cut, record } => {
                self.enter(Phase::Draining);
                self.settled(cut).await || {
                    self.enter(Phase::Cut);
                    self.settled(record).await
                }
            }
        };
        if settled {
            return;
        }
        let mut left = HashMap::new();
        self.0.send_if_modified(|state| {
            left = std::mem::take(&mut state.live);
            false
        });
        for (id, task) in left {
            if let Some(task) = task {
                tracing::error!(
                    message_id = %id,
                    "an outbound send did not stop with its lease; its outcome is unknown"
                );
                task.abort();
            }
        }
    }

    fn enter(&self, phase: Phase) {
        self.0
            .send_modify(|state| state.phase = state.phase.max(phase));
    }

    /// Whether every accepted call ended by `end`.
    async fn settled(&self, end: Instant) -> bool {
        let mut state = self.0.subscribe();
        timeout_at(end, state.wait_for(|state| state.live.is_empty()))
            .await
            .is_ok()
    }
}

/// One accepted call. The end of the lease waits until it is dropped.
pub(in crate::comms_activation) struct Live {
    sends: Sends,
    lease: u64,
    id: Uuid,
}

impl Live {
    /// Runs `work` until the lease cuts it. Work that the lease cut before is never begun.
    pub(in crate::comms_activation) async fn run<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> Result<T, Interrupted> {
        let cut = self.cut_by(&self.sends.0.borrow());
        if let Some(how) = cut {
            return Err(how);
        }
        tokio::select! {
            biased;
            done = work => Ok(done),
            how = self.interrupted() => Err(how),
        }
    }

    async fn interrupted(&self) -> Interrupted {
        let mut state = self.sends.0.subscribe();
        let cut = state.wait_for(|state| self.cut_by(state).is_some()).await;
        cut.ok()
            .and_then(|state| self.cut_by(&state))
            .unwrap_or(Interrupted::Lost)
    }

    fn cut_by(&self, state: &State) -> Option<Interrupted> {
        match state.phase {
            _ if state.lease != self.lease => Some(Interrupted::Lost),
            Phase::Open | Phase::Draining => None,
            Phase::Cut => Some(Interrupted::Ending),
            Phase::Lost => Some(Interrupted::Lost),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.sends.0.send_if_modified(|state| {
            state.live.remove(&self.id);
            state.live.is_empty() && state.phase != Phase::Open
        });
    }
}
