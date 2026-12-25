//! Generation admission and retirement for the channel runtime.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::{ActivationError, Active, ActiveChannel, ChannelRuntime, Connected, State};
use crate::adapter::{AdapterError, ChannelAdapter};

/// Admits a channel generation's outbound steps and sink writes until it retires.
pub struct Gate {
    /// Whether the gate is open, and how many admissions are outstanding.
    state: Mutex<(bool, usize)>,
    released: Notify,
}

/// One admitted step or write; the generation's retirement waits for it to drop.
pub struct Admission {
    gate: Arc<Gate>,
}

impl Gate {
    /// An open gate.
    pub fn new() -> Arc<Self> {
        let state = Mutex::new((true, 0));
        Arc::new(Self {
            state,
            released: Notify::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, (bool, usize)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An admission, or `None` once the gate is closed: the check and the count are one step.
    pub fn admit(self: &Arc<Self>) -> Option<Admission> {
        let mut state = self.state();
        state.0.then(|| {
            state.1 += 1;
            Admission {
                gate: Arc::clone(self),
            }
        })
    }

    /// Refuses every later admission.
    pub fn close(&self) {
        self.state().0 = false;
    }

    /// Whether the gate is closed with an admission still outstanding.
    pub fn draining(&self) -> bool {
        let state = self.state();
        !state.0 && state.1 > 0
    }

    /// Returns once no admission is outstanding. Untimed: admitted writes finish.
    async fn drained(&self) {
        loop {
            let mut released = std::pin::pin!(self.released.notified());
            released.as_mut().enable();
            if self.state().1 == 0 {
                return;
            }
            released.await;
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.gate.state().1 -= 1;
        self.gate.released.notify_waiters();
    }
}

/// Runs a Discord gateway future under a generation's gate.
///
/// The Discord gateway checks the gate only inside this scope: discovery, each dial and each
/// RESUME/IDENTIFY send is admitted through it. The production Discord runner always applies
/// it. Outside it no gateway step is gated, and behavior is unchanged.
pub fn gateway_scope<F: Future>(gate: Arc<Gate>, run: F) -> impl Future<Output = F::Output> {
    crate::discord_gateway::closure_scope(gate, run)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Pending,
    Done,
    Failed,
}

/// A retired generation's job and adapter: `handle` clears only with `joined`, `adapter` at `Done`.
struct JobSlot {
    handle: Option<JoinHandle<()>>,
    joined: bool,
    adapter: Option<Arc<dyn ChannelAdapter>>,
}

/// The barrier a retired generation leaves under its name until it is observed `Done`.
pub(super) struct Retirement {
    id: u64,
    outcome: watch::Receiver<Outcome>,
    gate: Arc<Gate>,
    job: Arc<tokio::sync::Mutex<JobSlot>>,
}

impl Retirement {
    /// The outcome; a teardown whose sender went while pending has `Failed`.
    fn outcome(&self) -> Outcome {
        match *self.outcome.borrow() {
            Outcome::Pending if self.outcome.has_changed().is_err() => Outcome::Failed,
            outcome => outcome,
        }
    }

    /// Spawns a teardown with a fresh outcome on `handle`: drain, then join, then disconnect.
    fn spawn(&mut self, handle: &Handle) -> watch::Receiver<Outcome> {
        let (sender, outcome) = watch::channel(Outcome::Pending);
        self.outcome = outcome.clone();
        let (gate, job) = (self.gate.clone(), self.job.clone());
        handle.spawn(async move {
            gate.drained().await;
            let mut slot = job.lock().await;
            if let Some(handle) = slot.handle.as_mut() {
                handle.abort();
                // Any join result, a cancellation or a panic included, proves the job ended.
                drop(handle.await);
                (slot.handle, slot.joined) = (None, true);
            }
            // An unproven join fails closed before disconnect, and the barrier stays (A18 H2).
            let (joined, adapter) = (slot.joined, slot.adapter.clone());
            drop(slot);
            let Some(adapter) = adapter.filter(|_| joined) else {
                sender.send_replace(Outcome::Failed);
                return;
            };
            let done = adapter.disconnect().await.is_ok();
            if done {
                job.lock().await.adapter = None;
            }
            drop(adapter);
            sender.send_replace(if done { Outcome::Done } else { Outcome::Failed });
        });
        outcome
    }
}

/// Waits until `outcome` is no longer pending or its teardown has gone.
pub(super) async fn settled(mut outcome: watch::Receiver<Outcome>) {
    drop(
        outcome
            .wait_for(|outcome| *outcome != Outcome::Pending)
            .await,
    );
}

/// Retires `active` within the caller's state section: closes its gate, registers its barrier
/// under `name`, then spawns its teardown on `handle`, with no await between the steps.
pub(super) fn retire(
    state: &mut State,
    handle: &Handle,
    name: &str,
    active: Active,
) -> watch::Receiver<Outcome> {
    active.gate.close();
    let slot = JobSlot {
        joined: active.job.is_none(),
        handle: active.job,
        adapter: Some(active.adapter),
    };
    let retiring = state.retiring.entry(name.to_owned()).or_default();
    retiring.push(Retirement {
        id: state.next_retirement,
        outcome: watch::channel(Outcome::Pending).1,
        gate: active.gate,
        job: Arc::new(tokio::sync::Mutex::new(slot)),
    });
    state.next_retirement += 1;
    let registered = retiring.len() - 1;
    retiring[registered].spawn(handle)
}

/// Retires every published generation and returns the outcome of every barrier.
pub(super) fn retire_all(state: &mut State, handle: &Handle) -> Vec<watch::Receiver<Outcome>> {
    let active: Vec<_> = state.active.drain().collect();
    for (name, active) in active {
        drop(retire(state, handle, &name, active));
    }
    let barriers = state.retiring.values().flatten();
    barriers.map(|barrier| barrier.outcome.clone()).collect()
}

impl ChannelRuntime {
    /// The published channel with its generation's gate, read in one section.
    pub fn admitting_channel(&self, name: &str) -> Option<(ActiveChannel, Arc<Gate>)> {
        self.state().active.get(name).map(|active| {
            let (config, adapter) = (active.channel.clone(), Arc::clone(&active.adapter));
            (ActiveChannel { config, adapter }, Arc::clone(&active.gate))
        })
    }

    /// Publishes `connected` and spawns its job in the section that observes every earlier
    /// generation of `name` `Done`. Each failed teardown is rerun once, on this attempt's
    /// handle. `Ok(false)` when the attempt is superseded.
    pub(super) async fn insert_after_barriers(
        &self,
        name: &str,
        live: impl Fn(&State) -> bool,
        connected: &mut Connected<'_>,
    ) -> Result<bool, ActivationError> {
        let mut reran = HashSet::new();
        loop {
            let waits: Vec<_> = {
                let mut guard = self.state();
                let state = &mut *guard;
                if !live(state) {
                    return Ok(false);
                }
                let barriers = state.retiring.entry(name.to_owned()).or_default();
                barriers.retain(|barrier| barrier.outcome() != Outcome::Done);
                for barrier in barriers.iter_mut() {
                    if barrier.outcome() != Outcome::Failed {
                        continue;
                    }
                    // A slot with neither a handle nor a join can never be joined: permanent.
                    let slot = barrier.job.try_lock();
                    let lost = slot.is_ok_and(|slot| !slot.joined && slot.handle.is_none());
                    if lost || !reran.insert(barrier.id) {
                        let detail = "previous channel generation did not shut down";
                        return Err(AdapterError::Transient(detail.into()).into());
                    }
                    barrier.spawn(&connected.handle);
                }
                if barriers.is_empty() {
                    let Some(mut active) = connected.active.take() else {
                        return Ok(false);
                    };
                    let runner = connected.runner.take();
                    active.job = runner.map(|runner| connected.handle.spawn(runner));
                    state.active.insert(name.to_owned(), active);
                    state.init_errors.remove(name);
                    return Ok(true);
                }
                barriers
                    .iter()
                    .map(|barrier| barrier.outcome.clone())
                    .collect()
            };
            for outcome in waits {
                settled(outcome).await;
            }
        }
    }
}
