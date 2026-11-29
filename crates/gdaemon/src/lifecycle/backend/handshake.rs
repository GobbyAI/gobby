//! Supervision of the worker handshake: how a child's handshake ends while the child is supervised,
//! and what a failed handshake does to the supervisor.

use tokio::sync::watch;

use super::stop::InFlight;
use super::{BackendStatus, BackendSupervisor, SupervisorExit, monitor::Pulse, shutdown_signal};
use crate::family_start::{Disposition, disposition};
use crate::lifecycle::{
    services::{LIFESPAN_START_ORDER, run_worker_start},
    worker_channel::WorkerAttachment,
    worker_handshake::{
        CONTENT_STEPS, HandshakeOutcome, WorkerCallError, WorkerHandshake, handshake_outcome,
    },
    worker_phases::{RecoveryFailure, WorkerStartError, initialize_phases, public_refusal_reason},
};
use crate::startup::progress::shared;

/// How a child's handshake ended.
pub(super) enum HandshakeStep<'a> {
    /// The worker answered, and its session is bound.
    Ready,
    /// The start failed. Its classification decides what the supervisor does next.
    Failed(WorkerStartError),
    /// A shutdown was requested before the handshake ended.
    Shutdown,
    /// The lease was lost before the handshake ended.
    LeaseLost,
    /// The start exchange moves to the stop driver.
    #[allow(
        dead_code,
        reason = "the stop select constructs this during implementation"
    )]
    Interrupted { in_flight: InFlight<'a> },
    /// The worker's readiness deadline ended its attempt.
    #[allow(
        dead_code,
        reason = "the readiness select constructs this during implementation"
    )]
    NeverReady { in_flight: InFlight<'a> },
}

impl BackendSupervisor {
    /// Runs the handshake over the child's attachment, then the initialize phases once it answers
    /// Ready (Rust mode only), then the worker start list, then the recovery order when a driver
    /// is installed. The order's horizon for a later spawn is the instant the worker's listener
    /// reported bound, and a list that ends unbound never reaches the order. While they run, the
    /// supervisor keeps heartbeating and watches for shutdown, so a stalled worker cannot hold
    /// either. The startup-progress state's spawn records are reset first, because each worker
    /// process starts its phases afresh.
    pub(super) async fn await_handshake(
        &self,
        attachment: &mut WorkerAttachment,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
    ) -> HandshakeStep<'_> {
        let progress = shared();
        progress.begin_spawn();
        let start = async {
            let WorkerAttachment {
                link,
                session,
                credential,
            } = attachment;
            let handshake = self
                .handshake_worker(link, session, credential)
                .await
                .map_err(WorkerStartError::Handshake)?;
            if let WorkerHandshake::Ready(_) = handshake {
                initialize_phases(link, session, CONTENT_STEPS, progress).await?;
                run_worker_start(
                    link,
                    session,
                    self.service_list(),
                    LIFESPAN_START_ORDER,
                    self.recovery_driver(),
                    &**progress,
                )
                .await?;
            }
            Ok::<(), WorkerStartError>(())
        };
        tokio::pin!(start);
        loop {
            tokio::select! { biased;
                outcome = &mut start => {
                    return match outcome {
                        Ok(()) => HandshakeStep::Ready,
                        Err(error) => HandshakeStep::Failed(error),
                    };
                }
                _ = shutdown_signal(shutdown) => return HandshakeStep::Shutdown,
                beaten = pulse.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                        return HandshakeStep::LeaseLost;
                    }
                }
            }
        }
    }

    /// Applies a failed handshake. A sticky failure refuses the supervisor with a fixed reason
    /// and returns the exit; a crash returns None, and the supervisor respawns the child.
    pub(super) fn handle_handshake_failure(
        &self,
        error: &WorkerStartError,
    ) -> Option<SupervisorExit> {
        if let Some(driver) = self.recovery_driver() {
            driver.reset_admission();
        }
        let reason = match error {
            WorkerStartError::Handshake(error) | WorkerStartError::Initialize(error)
                if handshake_outcome(error) == HandshakeOutcome::Crash =>
            {
                return None;
            }
            WorkerStartError::Handshake(error) => {
                format!("worker handshake failed: {}", sticky_class(error))
            }
            WorkerStartError::Initialize(error) => {
                format!("worker initialize failed: {}", sticky_class(error))
            }
            WorkerStartError::PhaseRefused { phase, message } => {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "worker phase {phase} refused the start: {message}"
                );
                public_refusal_reason(phase)
            }
            // The phase sequence logged it and recorded the fixed error.
            WorkerStartError::PhaseFailed { .. } => return None,
            WorkerStartError::Recovery {
                cause: RecoveryFailure::Interrupted | RecoveryFailure::Aborted,
                ..
            } => return Some(SupervisorExit::Stopped),
            // A recovery call's crash: the next spawn reruns the order from the top.
            WorkerStartError::Recovery {
                cause: RecoveryFailure::Call(_),
                ..
            } => return None,
            // The order logged it.
            WorkerStartError::Recovery {
                cause: RecoveryFailure::BarrierIncomplete,
                ..
            } => return None,
            // A start that failed before its listener was bound is respawned.
            WorkerStartError::Recovery {
                cause: RecoveryFailure::StartBeforeBind { .. },
                ..
            } => return None,
            WorkerStartError::Recovery {
                cause: RecoveryFailure::Fatal(failure),
                ..
            } => match disposition(failure) {
                Disposition::Exit => return None,
                Disposition::Refuse { reason } => reason,
            },
        };
        self.state.send_replace(BackendStatus::Refused { reason });
        Some(SupervisorExit::Refused)
    }
}

/// The fixed name of a failure's class. The reason never carries the worker's own text.
fn sticky_class(error: &WorkerCallError) -> &'static str {
    match error {
        WorkerCallError::CredentialMissing => "credential_missing",
        WorkerCallError::RequestTooLarge { .. } => "request_too_large",
        WorkerCallError::Unknown(_) => "unknown_outcome",
        WorkerCallError::Protocol(_) => "protocol",
        WorkerCallError::Refused(_) => "refused",
        WorkerCallError::OpFailed(_) => "op_failed",
    }
}
