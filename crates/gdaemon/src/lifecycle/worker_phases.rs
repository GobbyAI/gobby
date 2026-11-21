//! The worker's initialize phases, sent in declaration order after the handshake answers Ready
//! (Rust mode only), and how each phase's outcome ends a child's start.

use super::worker_handshake::{ContentSteps, WorkerCallError, WorkerChannel, WorkerSession};
use crate::startup::progress::StartupProgress;

/// Why a Rust-mode worker's start did not finish.
#[derive(Debug)]
pub enum WorkerStartError {
    /// The handshake failed.
    Handshake(WorkerCallError),
    /// An initialize call failed: its reply was lost, invalid, or an error from its set.
    Initialize(WorkerCallError),
    /// The worker refused the start at `phase`, an `INIT_PHASES` id Rust sent.
    PhaseRefused {
        phase: &'static str,
        message: String,
    },
    /// The worker's `phase` failed.
    PhaseFailed {
        phase: &'static str,
        message: String,
        error_type: String,
    },
}

/// Sends `initialize` for each phase in declaration order and records the outcome in `progress`.
pub async fn initialize_phases<C: WorkerChannel>(
    _channel: &mut C,
    _session: &mut WorkerSession,
    _steps: ContentSteps,
    _progress: &StartupProgress,
) -> Result<(), WorkerStartError> {
    Ok(())
}

/// The public reason of a refusal at `phase`. It never carries the worker's text.
pub fn public_refusal_reason(_phase: &'static str) -> String {
    String::new()
}

#[cfg(test)]
mod tests;
