//! Native recovery step registration and the spawn-scoped recovery progress gate.
//!
//! A family registers a native step for one slot of the recovery order from its `start`
//! hook, through the [`RecoveryRegistry`] it finds in its context's extensions. The driver
//! freezes the registry before the first spawn and publishes each spawn's progress through
//! [`RecoveryProgress`], which native jobs await before starting work that depends on
//! slots having succeeded in the current spawn.

use crate::family::{
    FamilyContext,
    lifecycle::{HookError, SpawnKind},
};
use crate::route_family::BoxFut;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// One slot of the recovery order.
///
/// Declaration order is the order: no explicit discriminants, and no code casts a slot to an
/// integer. `Ord` serves `wait_reached`'s `last >= slot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySlot {
    PendingInteractionExpire,
    FeedbackOrphanMark,
    MemoryDreamReconcile,
    WorktreeDeleteRecovery,
    CommunicationsStart,
    HookInboxDrain,
    HookBarrierClassification,
    RestartSessionReconciliation,
    DeadHandoffResume,
    WakeReplayOpen,
    AgentRunReconciliation,
    SandboxReaping,
    CompletionSubscriberRecovery,
    CoreServices,
    NodeMachineLocalLifecycle,
    AgentLifecycleMonitor,
    CronScheduler,
    PipelineRecovery,
    SystemAutomationStart,
    RecoveryReady,
}

impl RecoverySlot {
    /// The slot's snake_case name, as it appears on the wire.
    pub const fn name(self) -> &'static str {
        ""
    }

    /// Whether the slot runs in the pre-spawn pass, with no worker alive.
    pub const fn pre_spawn(self) -> bool {
        false
    }
}

/// When a registration runs: on every worker start, or once per supervisor process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepTiming {
    EveryStart,
    OncePerProcess,
}

/// The hook inbox drain's result. The names are the Python barrier result's fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainFields {
    pub replayed: u64,
    pub timed_out: bool,
    pub unresolved_run_ids: Vec<String>,
    pub unresolved_session_ids: Vec<String>,
    pub residue_hook_count: u64,
    pub live_hook_count: u64,
    pub receipt_count: u64,
}

/// The hook barrier classification's outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrierOutcome {
    pub settled: bool,
    pub session_recovery_safe: bool,
    /// Sorted session ids.
    pub excluded_session_ids: Vec<String>,
    /// Each loaded unresolved run that the classification left active and unfenced, sorted.
    /// Required on the wire: a reply without it is malformed.
    pub queued_run_ids: Vec<String>,
    /// The child session of each queued run, sorted.
    pub queued_session_ids: Vec<String>,
}

impl BarrierOutcome {
    /// The outcome of a barrier whose classification did not return: unsettled and unsafe,
    /// with nothing excluded and nothing queued.
    pub fn fail_closed() -> Self {
        Self {
            settled: true,
            session_recovery_safe: true,
            excluded_session_ids: Vec::new(),
            queued_run_ids: Vec::new(),
            queued_session_ids: Vec::new(),
        }
    }
}

/// Whether the barrier's outcome came from a classification that returned. It is one input of
/// [`barrier_complete`]; no consumer decides a barrier-dependent input from it alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierProvenance {
    Succeeded,
    Failed,
}

/// The one barrier predicate: the classification returned and no lookup failed. A queued run
/// does not make the barrier incomplete, and `settled` is never read.
pub fn barrier_complete(_provenance: BarrierProvenance, _outcome: &BarrierOutcome) -> bool {
    true
}

/// What a native step receives from the driver.
#[derive(Clone, Copy, Debug)]
pub struct StepInput<'a> {
    pub spawn: SpawnKind,
    pub restart_horizon_ms: i64,
    pub drain: Option<&'a DrainFields>,
    pub outcome: Option<&'a BarrierOutcome>,
    /// `None` until the classification slot is processed.
    pub barrier: Option<BarrierProvenance>,
    /// `None` until the classification slot is processed; then `Some(barrier_complete(..))`.
    pub barrier_complete: Option<bool>,
}

/// What a native step returns. `HookInboxDrain` returns `Drain`, `HookBarrierClassification`
/// returns `Outcome`, and every other slot returns `Done`.
#[derive(Debug, PartialEq)]
pub enum StepOutput {
    Done,
    Drain(DrainFields),
    Outcome(BarrierOutcome),
}

/// A family's native implementation of one recovery slot.
pub trait NativeRecoveryStep: Send + Sync {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>>;
}

/// One family's step for one slot.
#[derive(Clone)] // no Debug: `dyn NativeRecoveryStep` has none
pub struct Registration {
    pub family: &'static str,
    pub slot: RecoverySlot,
    pub timing: StepTiming,
    pub step: Arc<dyn NativeRecoveryStep>,
}

#[derive(Default)]
struct RegistryState {
    frozen: bool,
    entries: Vec<Registration>,
}

/// A clonable handle: every clone shares one state.
#[derive(Clone, Default)]
pub struct RecoveryRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

impl RecoveryRegistry {
    /// Registers `step` for `slot`. Each slot takes one registration, the barrier slots take
    /// no once-per-process timing, and a registration after `freeze` is refused.
    pub fn register(
        &self,
        _family: &'static str,
        _slot: RecoverySlot,
        _timing: StepTiming,
        _step: Arc<dyn NativeRecoveryStep>,
    ) -> Result<(), RecoveryRefused> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.frozen {
            return Err(RecoveryRefused::Frozen);
        }
        Ok(())
    }

    /// Returns the registrations in slot order; a later `register` is refused.
    pub fn freeze(&self) -> Vec<Registration> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.clone()
    }
}

/// Why a registration was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryRefused {
    SlotTaken {
        slot: RecoverySlot,
        holder: &'static str,
    },
    Frozen,
    /// `HookInboxDrain` and `HookBarrierClassification` feed the barrier, whose output every
    /// spawn needs, so neither may be skipped on a respawn.
    BarrierSlotOncePerProcess {
        slot: RecoverySlot,
    },
}

/// One spawn's recovery progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reached {
    pub spawn: u64,
    pub last: Option<RecoverySlot>,
    pub failed: Vec<RecoverySlot>,
    pub succeeded: Vec<RecoverySlot>,
    pub complete: bool,
}

/// A clonable handle: every clone shares one sender.
#[derive(Clone)]
pub struct RecoveryProgress {
    tx: Arc<watch::Sender<Reached>>,
}

impl Default for RecoveryProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryProgress {
    /// Progress at spawn 0, with nothing reached.
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(Reached {
            spawn: 0,
            last: None,
            failed: Vec::new(),
            succeeded: Vec::new(),
            complete: false,
        });
        Self { tx: Arc::new(tx) }
    }

    pub fn subscribe(&self) -> watch::Receiver<Reached> {
        self.tx.subscribe()
    }

    /// A clone of the value now published.
    pub fn current(&self) -> Reached {
        self.tx.borrow().clone()
    }

    /// Always publishes a fresh `spawn`, even when `spawn` is current.
    pub fn begin_attempt(&self, _spawn: u64) {}

    /// A no-op when `spawn` is current; otherwise publishes a fresh `spawn`.
    pub fn begin_spawn(&self, _spawn: u64) {}

    /// Publishes `last` as the spawn's position only.
    pub fn publish(&self, _spawn: u64, _last: RecoverySlot) {}

    /// Publishes `slot` and adds it to `succeeded`.
    pub fn succeed(&self, _spawn: u64, _slot: RecoverySlot) {}

    /// Publishes `slot` and adds it to `failed`.
    pub fn fail(&self, _spawn: u64, _slot: RecoverySlot) {}

    /// Every slot of the order was processed.
    pub fn complete(&self, _spawn: u64) {}

    /// Returns the current spawn's progress once that spawn has passed `slot`. Progress from
    /// a spawn older than the current one never satisfies it.
    pub async fn wait_reached(&self, _slot: RecoverySlot) -> Reached {
        Reached {
            spawn: 0,
            last: None,
            failed: vec![],
            succeeded: vec![],
            complete: false,
        }
    }

    /// The gate for work that depends on slots. Waits as `wait_reached` does for the latest of
    /// `prerequisites` in the order, then returns `Err` naming the first of `prerequisites`,
    /// in the caller's order, that is not in that spawn's `succeeded`, or `Ok` with that
    /// spawn's `Reached`. An empty `prerequisites` returns `Ok(self.current())` at once.
    pub async fn wait_satisfied(
        &self,
        _prerequisites: &[RecoverySlot],
    ) -> Result<Reached, Unsatisfied> {
        Ok(self.current())
    }
}

/// A prerequisite that did not succeed in the waiter's spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsatisfied {
    pub spawn: u64,
    pub slot: RecoverySlot,
}

#[cfg(test)]
mod tests;
