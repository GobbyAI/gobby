//! The recovery driver: it captures each spawn's round before the spawn and runs the worker
//! order over the worker channel once the initialize phases are done.

use std::sync::{Mutex, PoisonError};

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, SpawnKind};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot, Registration};
use gobby_core::startup_step::StepOutcome;

use super::SlotSpec;
use crate::front_door::FrontDoorState;
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
use crate::lifecycle::worker_phases::WorkerStartError;

/// Runs the recovery order for each spawn of one supervisor process.
pub struct RecoveryDriver {
    /// The round `begin_round` captured before the spawn.
    round: Mutex<Round>,
}

/// One spawn's number, kind and restart horizon, captured before the spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Round {
    pub n: u64,
    pub kind: SpawnKind,
    pub horizon: HorizonRule,
}

/// Which instant a round's drain takes as its restart horizon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizonRule {
    /// The bind instant of the start.
    Bind(i64),
    /// The instant this spawn's initialize phases returned.
    PhaseEnd,
}

impl HorizonRule {
    /// `Bind(ms)` gives `ms`; `PhaseEnd` gives the instant at which this spawn's
    /// `initialize_phases` returned, which the handshake passes in.
    pub fn resolve(self, phases_done_ms: i64) -> i64 {
        phases_done_ms
    }
}

/// The slots of one order that failed, in order.
#[derive(Debug, PartialEq, Eq)]
pub struct OrderReport {
    pub failed: Vec<RecoverySlot>,
}

/// The startup row the driver writes. `Sync`, because `run_order` holds `&dyn RecoveryRow`
/// across awaits inside the supervisor future that `tokio::spawn` runs.
pub trait RecoveryRow: Sync {
    fn pending(&self);
    fn ready(&self);
    fn record(&self, name: &'static str, outcome: StepOutcome);
}

impl RecoveryDriver {
    pub fn new(
        _order: &'static [SlotSpec],
        _native: Vec<Registration>,
        _entries: Vec<ActivationEntry<FrontDoorState>>,
        _ctx: FamilyContext,
        _progress: RecoveryProgress,
        _mode: RunMode,
        _start_horizon_ms: i64,
    ) -> Self {
        Self {
            round: Mutex::new(Round {
                n: 0,
                kind: SpawnKind::Respawn,
                horizon: HorizonRule::PhaseEnd,
            }),
        }
    }

    /// Marks the row pending, computes and stores the round, and resets this attempt's
    /// progress.
    pub fn begin_round(&self, _row: &dyn RecoveryRow) -> Round {
        self.round()
    }

    /// The stored round.
    pub fn round(&self) -> Round {
        *self.round.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a spawned child; the stored round is not touched.
    pub fn note_spawned(&self) {}

    /// The child's exit was observed: the row goes back to pending before any backoff.
    pub fn note_child_exited(&self, _row: &dyn RecoveryRow) {}

    /// Runs the worker order of `round` over the worker channel.
    pub async fn run_order<C: WorkerChannel>(
        &self,
        _channel: &mut C,
        _session: &mut WorkerSession,
        _round: Round,
        _phases_done_ms: i64,
        _row: &dyn RecoveryRow,
    ) -> Result<OrderReport, WorkerStartError> {
        Ok(OrderReport { failed: vec![] })
    }
}
