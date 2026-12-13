//! Stores a run's terminal output, then stops the terminal, as `capture_then_kill_async` does
//! in `src/gobby/agents/capture.py`.
//!
//! Dormant. No host binds [`RunTerminal`] yet.
//! The stop runs outside the write fence. The last fenced write before it is the capture, or
//! the intent when nothing is captured.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::effects::EffectFailure;
use crate::runs::{RunReadError, RunStatus};
use crate::termination::{SandboxViolations, TerminationIntent};

/// A terminal's full text, and how much of it the host dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedOutput {
    pub text: String,
    pub truncated: bool,
    /// `None` when the host could not count them.
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// One run's terminal, on the machine that owns it.
pub trait RunTerminal: Send + Sync {
    /// Whether the host still holds the terminal.
    fn present(&self) -> BoxFut<'_, Result<bool, EffectFailure>>;

    /// The terminal's output, or `None` when the host returned none.
    fn capture(&self) -> BoxFut<'_, Result<Option<CapturedOutput>, EffectFailure>>;

    /// Stops the terminal. `false` means the host did not confirm that it stopped.
    fn stop(&self) -> BoxFut<'_, Result<bool, EffectFailure>>;
}

/// How a terminal came to be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopEffect {
    Killed,
    AlreadyAbsent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedTerminal {
    pub effect: StopEffect,
    /// The text captured by this call, or the note stored in its place when capture failed.
    pub captured: Option<String>,
}

/// Why a termination did not finish. Once the intent is stored, every failure keeps it.
#[derive(Debug)]
pub enum StopFailure {
    NotFound,
    /// The run is not pending or running.
    NotActive {
        status: RunStatus,
    },
    /// The intent or the capture could not be stored, so nothing was stopped.
    Storage(RunReadError),
    /// Another capture took the slot, so nothing was stopped.
    CaptureConflict,
    /// The host could not say whether the terminal is there.
    Presence(EffectFailure),
    /// The host failed to stop the terminal, or it outlived the stop.
    Stop(Option<EffectFailure>),
    /// The terminal is gone, but the run's ending could not be stored.
    Ending(RunReadError),
}

#[derive(Debug, Clone, Copy)]
pub struct RunTermination<'a> {
    pub intent: TerminationIntent<'a>,
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndedRun {
    /// The stored status, which another writer may have set first.
    pub status: RunStatus,
    pub effect: StopEffect,
}

/// Records the intent, stores the terminal's output and stops the terminal. The run stays
/// active, with its intent, for the caller to end.
pub async fn capture_then_stop(
    _pool: &Pool,
    _terminal: &dyn RunTerminal,
    _intent: &TerminationIntent<'_>,
) -> Result<StoppedTerminal, StopFailure> {
    Err(StopFailure::NotFound)
}

/// [`capture_then_stop`], then ends the run, its terminal row and its sessions in one
/// transaction. Delivers no completion.
pub async fn terminate_run(
    _pool: &Pool,
    _terminal: &dyn RunTerminal,
    _sessions: StatusSink,
    _request: &RunTermination<'_>,
) -> Result<EndedRun, StopFailure> {
    Err(StopFailure::NotFound)
}
