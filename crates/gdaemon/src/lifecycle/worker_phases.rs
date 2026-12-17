//! The worker's initialize phases, sent in declaration order after the handshake answers Ready
//! (Rust mode only), and how each phase's outcome ends a child's start.
//!
//! A `ready` reply sends the next phase, and a ready last phase finishes the start. A `refused`
//! reply ends the sequence with `PhaseRefused`, which the supervisor makes sticky with the
//! phase's fixed public reason. A `failed` reply records the phase's fixed error on the
//! startup-progress row and ends with `PhaseFailed`, a crash. A call error ends with
//! `Initialize`. The worker's message and error type reach only the daemon log.

use super::worker_handshake::{
    ContentSteps, INIT_PHASES, WorkerCallError, WorkerChannel, WorkerSession,
    perform_initialize_with_cron_handlers,
};
use crate::startup::progress::StartupProgress;
use crate::startup::sequence::{ContentStep, NativeContentSteps};
use gobby_core::family::lifecycle::StartFailure;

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
    /// The `phase` failed in the worker or in its native owner.
    PhaseFailed {
        phase: &'static str,
        message: String,
        error_type: String,
    },
    /// The recovery order ended the start at `step`.
    Recovery {
        step: &'static str,
        cause: RecoveryFailure,
    },
}

/// Why the recovery order ended a start.
#[derive(Debug)]
pub enum RecoveryFailure {
    /// An in-progress worker start was interrupted by a stop or lost lease.
    Interrupted,
    /// The order could not start another exchange on its fenced attachment.
    Aborted,
    /// A recovery call failed with a crash-class error.
    Call(WorkerCallError),
    /// A native step failed fatally.
    Fatal(StartFailure),
    /// The order ran every slot, and its hook replay barrier was incomplete.
    BarrierIncomplete,
    /// A start list entry failed before the worker's listener was bound; `entry` names it.
    StartBeforeBind { entry: &'static str },
}

impl WorkerStartError {
    pub(crate) fn from_fence(
        step: &'static str,
        fence: super::worker_handshake::StartFence,
    ) -> Self {
        use super::worker_handshake::StartFence;
        let cause = match fence {
            StartFence::ReservedStop => RecoveryFailure::Aborted,
            StartFence::Interrupted => RecoveryFailure::Interrupted,
        };
        Self::Recovery { step, cause }
    }

    pub(crate) fn from_exchange(
        step: &'static str,
        error: WorkerCallError,
        fallback: impl FnOnce(WorkerCallError) -> Self,
    ) -> Self {
        match error {
            WorkerCallError::Fenced(fence) => Self::from_fence(step, fence),
            error => fallback(error),
        }
    }
}

/// Sends `initialize` for each phase in declaration order and records the outcome in `progress`.
/// The first phase's `install_dir` is kept on `progress`; a ready last phase finishes it.
pub async fn initialize_phases<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    steps: ContentSteps,
    progress: &StartupProgress,
) -> Result<(), WorkerStartError> {
    initialize_phases_with_native_templates(channel, session, steps, progress, None).await
}

/// Initialize one worker generation and run its selected native publisher after refusal.
pub async fn initialize_phases_with_native_templates<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    steps: ContentSteps,
    progress: &StartupProgress,
    native_templates: Option<&NativeContentSteps>,
) -> Result<(), WorkerStartError> {
    initialize_phases_with_native_content(channel, session, steps, progress, native_templates, None)
        .await
}

/// Initialize a worker with independently selected native bundled and landed publishers.
pub async fn initialize_phases_with_native_content<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    steps: ContentSteps,
    progress: &StartupProgress,
    native_templates: Option<&NativeContentSteps>,
    native_landed_import: Option<&ContentStep>,
) -> Result<(), WorkerStartError> {
    initialize_phases_with_native_owners(
        channel,
        session,
        steps,
        progress,
        native_templates,
        native_landed_import,
        &[],
    )
    .await
}

pub(super) async fn initialize_phases_with_native_owners<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    mut steps: ContentSteps,
    progress: &StartupProgress,
    native_templates: Option<&NativeContentSteps>,
    native_landed_import: Option<&ContentStep>,
    cron_handlers: &[&str],
) -> Result<(), WorkerStartError> {
    if native_templates.is_some() {
        steps.check_bundled_content = false;
        steps.sync_bundled = false;
    }
    if native_landed_import.is_some() {
        steps.import_landed = false;
    }
    for phase in INIT_PHASES {
        let reply =
            perform_initialize_with_cron_handlers(channel, session, phase, steps, cron_handlers)
                .await
                .map_err(|error| {
                    WorkerStartError::from_exchange(phase, error, WorkerStartError::Initialize)
                })?;
        if let Some(dir) = reply.install_dir.as_deref() {
            progress.set_install_dir(dir);
        }
        let message = reply.message.unwrap_or_default();
        // The decoder admits only the three statuses of the contract's per-status table.
        match reply.status.as_str() {
            "ready" => {}
            "refused" => return Err(WorkerStartError::PhaseRefused { phase, message }),
            _ => {
                let error_type = reply.error_type.unwrap_or_default();
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "worker phase {phase} failed ({error_type}): {message}"
                );
                progress.record_phase_failed(phase);
                return Err(WorkerStartError::PhaseFailed {
                    phase,
                    message,
                    error_type,
                });
            }
        }
        if phase == INIT_PHASES[1] {
            for publish in native_templates
                .into_iter()
                .flat_map(|templates| &templates.0)
            {
                if let Err(error) = publish().await {
                    tracing::warn!(
                        target: "gobby.templates",
                        error = %format_args!("{error:#}"),
                        "Native startup publication failed"
                    );
                }
            }
            if let Some(import_landed) = native_landed_import
                && import_landed().await.is_err()
            {
                let phase = INIT_PHASES[2];
                let message = "Native landed workflow import failed";
                tracing::warn!(target: "gobby.templates", "{message}");
                progress.record_phase_failed(phase);
                return Err(WorkerStartError::PhaseFailed {
                    phase,
                    message: message.into(),
                    error_type: "NativeLandedImport".into(),
                });
            }
        }
    }
    progress.finish();
    Ok(())
}

/// The public reason of a refusal at `phase`. It never carries the worker's text: an
/// `INIT_PHASES` id names its phase, and any other value gets the generic text.
pub fn public_refusal_reason(phase: &'static str) -> String {
    if INIT_PHASES.contains(&phase) {
        format!("worker phase {phase} refused the start; see the daemon log")
    } else {
        "worker refused the start; see the daemon log".to_owned()
    }
}

#[cfg(test)]
mod tests;
