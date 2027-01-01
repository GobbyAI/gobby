//! Supervision of the worker handshake: how a child's handshake ends while the child is supervised,
//! and what a failed handshake does to the supervisor.

use anyhow::Result;
use gobby_core::family::ConfigEpoch;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use super::stop::{InFlight, StopEnd};
use super::{
    BackNotices, BackendChild, BackendStatus, BackendSupervisor, SupervisorExit, monitor::Pulse,
    shutdown_signal,
};
use crate::admin_lifecycle::bindings::WorkerNotices;
use crate::admin_lifecycle::ports::{Notice, NoticePort};
use crate::agent_tools::daemon_notices::MailboxNotices;
use crate::family_start::{ConfigEpochSource, Disposition, disposition};
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::{
    recovery::driver::OrderReport,
    services::run_worker_start,
    shutdown_intent::{IntentMarker, SpawnMarker},
    stop::budget::NOTICE,
    stop::control::{CommittedStop, StopRequests},
    worker_channel::{FencedChannel, WorkerAttachment},
    worker_exchange::StopFlag,
    worker_handshake::{
        CONTENT_STEPS, HandshakeOutcome, WorkerCallError, WorkerChannel, WorkerHandshake,
        WorkerSession, handshake_outcome, perform_invoke,
    },
    worker_ops::WorkerOps,
    worker_phases::{
        RecoveryFailure, WorkerStartError, initialize_phases_with_native_owners,
        public_refusal_reason,
    },
};
use crate::startup::progress::{StartupProgress, shared};

const READINESS_DEADLINE: Duration = Duration::from_secs(300);

/// How a child's handshake ended.
enum HandshakeStep<'a> {
    /// The worker answered, and its session is bound.
    Ready {
        attachment: WorkerAttachment,
        order: Option<OrderReport>,
    },
    /// The start failed. Its classification decides what the supervisor does next.
    Failed(WorkerStartError),
    /// The reservation stopped startup after its last admitted frame completed.
    Aborted(WorkerAttachment),
    /// The child did not finish startup before the readiness deadline.
    NeverReady { in_flight: InFlight<'a> },
    /// The start exchange moves to the stop driver.
    Interrupted {
        reason: StartInterrupt,
        in_flight: InFlight<'a>,
    },
}

/// What one spawn's start runs with: the child's attachment, its stop flag, and the marker
/// snapshot taken before the spawn.
struct SpawnStart {
    attachment: WorkerAttachment,
    flag: StopFlag,
    at_spawn: SpawnMarker,
}

enum StartInterrupt {
    Stop(Box<CommittedStop>),
    Signal,
    LeaseLost,
}

pub(super) enum StartNext {
    Serving,
    Respawn,
    Aborted,
    Crash,
    Exit(SupervisorExit),
}

impl From<StopEnd> for StartNext {
    fn from(end: StopEnd) -> Self {
        match end {
            StopEnd::Exit(exit) => Self::Exit(exit),
            StopEnd::Respawn => Self::Respawn,
        }
    }
}

impl BackendSupervisor {
    /// Runs the handshake over the child's attachment, then the initialize phases once it answers
    /// Ready (Rust mode only), then the worker start list, then the recovery order when a driver
    /// is installed. The order's horizon for a later spawn is the instant the worker's listener
    /// reported bound, and a list that ends unbound never reaches the order. While they run, the
    /// supervisor keeps heartbeating and watches for shutdown, so a stalled worker cannot hold
    /// either. The startup-progress state's spawn records are reset first, because each worker
    /// process starts its phases afresh.
    async fn await_handshake<'a>(
        &'a self,
        spawn: SpawnStart,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
        requests: &mut StopRequests,
        deadline: Instant,
    ) -> HandshakeStep<'a> {
        let SpawnStart {
            mut attachment,
            flag,
            at_spawn,
        } = spawn;
        #[cfg(test)]
        let test_deadline = self
            .test_readiness_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let readiness = async move {
            #[cfg(test)]
            let deadline = if let Some(receiver) = test_deadline
                && let Ok(Ok(override_at)) = tokio::time::timeout_at(deadline, receiver).await
            {
                deadline.min(override_at)
            } else {
                deadline
            };
            // An injected deadline already due is ready on this poll, before start is polled.
            if Instant::now() < deadline {
                sleep_until(deadline).await;
            }
        };
        tokio::pin!(readiness);
        let interrupted = StopFlag::new();
        let startup_interrupted = interrupted.clone();
        let mut start = Box::pin(async move {
            let outcome = self
                .start_attachment(&mut attachment, flag, startup_interrupted, &at_spawn)
                .await;
            (attachment, outcome)
        });
        let reason = loop {
            tokio::select! { biased;
                Some(stop) = requests.recv() => break Some(StartInterrupt::Stop(Box::new(stop))),
                _ = shutdown_signal(shutdown) => break Some(StartInterrupt::Signal),
                beaten = pulse.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "backend lease lost");
                        break Some(StartInterrupt::LeaseLost);
                    }
                }
                () = &mut readiness => break None,
                (attachment, outcome) = &mut start => return match outcome {
                    Ok(order) => HandshakeStep::Ready { attachment, order },
                    Err(WorkerStartError::Recovery {
                        cause: RecoveryFailure::Aborted | RecoveryFailure::Interrupted,
                        ..
                    }) => {
                        HandshakeStep::Aborted(attachment)
                    }
                    Err(error) => HandshakeStep::Failed(error),
                },
            }
        };
        interrupted.set();
        let in_flight: InFlight<'a> = Box::pin(async move {
            // A completed reply does not close the channel while the worker shuts down.
            // The drain drops this future, and the attachment, once it reaps the child.
            let (_attachment, _) = start.await;
            std::future::pending().await
        });
        match reason {
            Some(reason) => HandshakeStep::Interrupted { reason, in_flight },
            None => HandshakeStep::NeverReady { in_flight },
        }
    }

    pub(super) async fn initialize_worker<C: WorkerChannel>(
        &self,
        channel: &mut C,
        session: &mut WorkerSession,
        progress: &StartupProgress,
    ) -> Result<(), WorkerStartError> {
        let cron_handlers = self
            .owners
            .as_deref()
            .map(|owners| owners.native_cron_handlers())
            .unwrap_or_default();
        initialize_phases_with_native_owners(
            channel,
            session,
            CONTENT_STEPS,
            progress,
            self.native_templates.as_ref(),
            self.native_landed_import.as_ref(),
            &cron_handlers,
        )
        .await?;
        if session.cron_install_generation() == Some(session.generation()) {
            for handler in cron_handlers {
                session
                    .record_owner_skip(crate::lifecycle::ownership::OwnerKey::CronHandler(handler));
            }
        }
        Ok(())
    }

    async fn start_attachment(
        &self,
        attachment: &mut WorkerAttachment,
        flag: StopFlag,
        interrupted: StopFlag,
        at_spawn: &SpawnMarker,
    ) -> Result<Option<OrderReport>, WorkerStartError> {
        let progress = shared();
        progress.begin_spawn();
        let WorkerAttachment {
            link,
            session,
            credential,
        } = attachment;
        let mut channel = FencedChannel::new(link, flag).with_interruption(interrupted);
        let handshake = self
            .handshake_worker(&mut channel, session, credential)
            .await
            .map_err(|error| {
                WorkerStartError::from_exchange("handshake", error, WorkerStartError::Handshake)
            })?;
        let order = if let WorkerHandshake::Ready(_) = handshake {
            self.initialize_worker(&mut channel, session, progress)
                .await?;
            if self
                .config
                .environment
                .get(std::ffi::OsStr::new("GOBBY_NATIVE_EXTERNAL_MCP"))
                .is_some_and(|value| value == "1")
            {
                const OP: &str = "mcp_internal_inventory";
                let inventory = perform_invoke(&mut channel, session, OP, serde_json::json!({}))
                    .await
                    .map_err(|error| {
                        WorkerStartError::from_exchange(OP, error, WorkerStartError::Initialize)
                    })?;
                let mut inventory: super::super::worker_ops::McpInventory =
                    serde_json::from_value(inventory).map_err(|error| {
                        WorkerStartError::PhaseFailed {
                            phase: OP,
                            message: error.to_string(),
                            error_type: "InvalidMcpInventory".into(),
                        }
                    })?;
                for tools in inventory.values_mut() {
                    let mut entries: Vec<_> = std::mem::take(tools)
                        .into_iter()
                        .map(|(name, mut tool)| {
                            let position = tool
                                .as_object_mut()
                                .and_then(|metadata| {
                                    metadata.shift_remove("_gobby_registration_position")
                                })
                                .and_then(|number| number.as_u64())
                                .unwrap_or(u64::MAX);
                            (position, name, tool)
                        })
                        .collect();
                    // Legacy workers send no positions. Their entries stay alphabetical.
                    entries.sort_unstable_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
                    tools.extend(entries.into_iter().map(|(_, name, tool)| (name, tool)));
                }
                session.mcp_inventory = Some(inventory);
            }
            self.refresh_worker_config().await;
            if let Some(focus) = &self.terminal_focus {
                focus.restore(&mut channel, session).await?;
            }
            // The marker found before this spawn is cleared once its listener is bound.
            self.start_services(&mut channel, session, progress, &|| {
                at_spawn.clear_at_bind()
            })
            .await?
        } else {
            None
        };
        if let Some(fence) = channel.start_fence() {
            return Err(WorkerStartError::from_fence("worker_start", fence));
        }
        Ok(order)
    }

    async fn refresh_worker_config(&self) {
        let Some(context) = self.lease_work.family.as_ref() else {
            return;
        };
        let Some(source) = context.extension::<Arc<dyn ConfigEpochSource>>() else {
            return;
        };
        let publisher = context.config_publisher();
        // Read any active config the Worker published during initialization before starting
        // services. The poller may have read before the Worker published it.
        if let Err(reason) = publisher
            .reload(|| async {
                let epoch = source.read().await.map_err(|_| "config read failed")?;
                if epoch == ConfigEpoch::unpublished() {
                    return Err("active config is unpublished");
                }
                Ok(epoch)
            })
            .await
        {
            tracing::warn!(reason, "Worker startup could not adopt the active config");
        }
    }

    pub(crate) async fn start_services<C: WorkerChannel>(
        &self,
        channel: &mut C,
        session: &mut WorkerSession,
        progress: &StartupProgress,
        on_bound: &(dyn Fn() + Sync),
    ) -> Result<Option<OrderReport>, WorkerStartError> {
        let driver = self.recovery_driver();
        let list = if driver.is_some() {
            self.service_order
        } else {
            self.service_list()
        };
        Ok(run_worker_start(
            channel,
            session,
            list,
            self.lifespan_list(),
            driver,
            progress,
            on_bound,
        )
        .await?
        .order)
    }

    pub(super) async fn supervise_handshake(
        &self,
        backend: &mut BackendChild,
        attachment: WorkerAttachment,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
        requests: &mut StopRequests,
        markers: &mut IntentMarker,
    ) -> Result<StartNext> {
        let flag = StopFlag::new();
        self.stop.attach(flag.clone());
        let deadline = backend.spawned_at + READINESS_DEADLINE;
        let at_spawn = markers.at_spawn(self.stop.marker_slot().clone());
        let step = self
            .await_handshake(
                SpawnStart {
                    attachment,
                    flag: flag.clone(),
                    at_spawn,
                },
                shutdown,
                pulse,
                requests,
                deadline,
            )
            .await;
        let (stop, in_flight) = match step {
            HandshakeStep::Ready { attachment, order } => {
                let startup_entries = self
                    .recovery_driver()
                    .map(|driver| driver.startup_entries(&attachment.session))
                    .unwrap_or_default();
                self.attach_generation(attachment, flag.clone());
                // A backend without a recovery driver has no order and sends no BACK. The order
                // has run to readiness, so this round's admission is settled: BACK goes to a
                // round that opened, whichever non-opening step failed, as Python's runner sends
                // it once its subsystems started. The after_healthy hooks need a clean order.
                if let (Some(order), Some(driver), Some(client)) =
                    (order, self.recovery.as_ref(), self.worker_ops().current())
                {
                    let healthy = order.failed.is_empty();
                    let open = driver
                        .admission_for_round()
                        .is_some_and(|(admission, round)| {
                            let admission = admission.snapshot();
                            admission.generation == round && admission.state == AdmissionState::Open
                        });
                    let driver = driver.clone();
                    // Pin the notice to this generation even if the hooks outlive it.
                    let ops = WorkerOps::new(watch::channel(Some(client)).1);
                    let back_notices = self.back_notices.clone();
                    let generation_started_at = backend.spawn_started_at;
                    tokio::spawn(async move {
                        if healthy
                            && !flag.is_set()
                            && let Err(failure) = driver.run_after_healthy(&startup_entries).await
                        {
                            tracing::warn!(target: "gobby.lifecycle", ?failure, "after_healthy hook failed");
                        }
                        if open && !flag.is_set() {
                            let deadline = Instant::now() + NOTICE;
                            match back_notices {
                                BackNotices::Worker => {
                                    let ops = match driver.serve_pool() {
                                        Some(pool) => ops.under_lease(&pool),
                                        None => ops,
                                    };
                                    WorkerNotices::new(ops).send(Notice::Back, deadline).await
                                }
                                BackNotices::Mailbox { pool, machine_id } => {
                                    MailboxNotices::new(pool, machine_id, ops)
                                        .send_back(deadline, generation_started_at, &flag)
                                        .await
                                }
                                BackNotices::Unavailable => {}
                            }
                        }
                    });
                }
                return Ok(StartNext::Serving);
            }
            HandshakeStep::NeverReady { in_flight } => {
                tracing::warn!(target: "gobby.lifecycle", "worker readiness deadline elapsed; replacing the worker");
                self.drain_uncommitted_start(backend, Some(in_flight), pulse)
                    .await?;
                return Ok(StartNext::Crash);
            }
            HandshakeStep::Interrupted { reason, in_flight } => {
                let stop = match reason {
                    StartInterrupt::Stop(stop) => *stop,
                    StartInterrupt::Signal => pulse.through(None, self.signal_stop(requests)).await,
                    StartInterrupt::LeaseLost => {
                        return Ok(StartNext::Exit(
                            self.drain_after_lease_loss(backend, Some(in_flight), pulse)
                                .await?,
                        ));
                    }
                };
                (stop, Some(in_flight))
            }
            HandshakeStep::Aborted(attachment) => {
                // Keep the attachment open while the reservation owner decides its outcome.
                backend.worker = Some(attachment);
                tracing::info!(target: "gobby.daemon", "worker start aborted by the generation fence");
                let reserved = self.reserved_start_stop(shutdown, pulse, requests).await;
                match reserved {
                    Ok(Some(stop)) => (stop, None),
                    Ok(None) => {
                        self.drain_uncommitted_start(backend, None, pulse).await?;
                        return Ok(StartNext::Aborted);
                    }
                    Err(()) => {
                        return Ok(StartNext::Exit(
                            self.drain_after_lease_loss(backend, None, pulse).await?,
                        ));
                    }
                }
            }
            HandshakeStep::Failed(error) => {
                backend.kill_group()?;
                let status = pulse.through(None, backend.child.wait()).await?;
                pulse.through(None, backend.finish_stderr()).await;
                if let Some(exit) = self.handle_handshake_failure(&error) {
                    return Ok(StartNext::Exit(exit));
                }
                if status.code() == Some(78) {
                    return Ok(StartNext::Exit(self.refuse_on_exit_78()));
                }
                self.state.send_replace(BackendStatus::Stopped);
                return Ok(StartNext::Crash);
            }
        };
        self.stop_worker(stop, requests, backend, markers, pulse, in_flight)
            .await
            .map(StartNext::from)
    }

    async fn drain_uncommitted_start(
        &self,
        backend: &mut BackendChild,
        in_flight: Option<InFlight<'_>>,
        pulse: &mut Pulse<'_>,
    ) -> Result<()> {
        self.reset_admission();
        self.drain_uncommitted_worker(backend, in_flight, pulse)
            .await?;
        if let Some(driver) = self.recovery_driver() {
            // The in-flight readiness reply can mark the row ready during the drain.
            driver.note_child_exited(&**shared());
        }
        self.worker_reaped();
        Ok(())
    }

    async fn reserved_start_stop(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
        requests: &mut StopRequests,
    ) -> Result<Option<CommittedStop>, ()> {
        let mut started = self.stop.started();
        loop {
            tokio::select! { biased;
                Some(stop) = requests.recv() => return Ok(Some(stop)),
                _ = shutdown_signal(shutdown) => {
                    return Ok(Some(pulse.through(None, self.signal_stop(requests)).await));
                }
                () = async { drop(started.wait_for(|started| !*started).await) } => return Ok(None),
                beaten = pulse.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "backend lease lost");
                        return Err(());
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
            } => return None, // The select routes these to the drain before crash handling.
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
        WorkerCallError::Fenced(_) => "fenced",
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::FamilyContext;
    use gobby_core::recovery_step::RecoveryProgress;
    use serde_json::{Value, json};

    use super::*;
    use crate::lifecycle::backend::{BackendConfig, crash_delay};
    use crate::lifecycle::pid_file::{Role, claim_pid_file};
    use crate::lifecycle::recovery::driver::RecoveryDriver;
    use crate::lifecycle::worker_handshake::RunnerMode;

    #[tokio::test]
    async fn readiness_reply_during_drain_leaves_the_row_pending_in_backoff() -> Result<()> {
        let home = tempfile::tempdir()?;
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .expect("the test PID file is claimable");
        let config = BackendConfig::from_command_json(home.path(), Some(r#"["/usr/bin/true"]"#))?;
        let mut backend = BackendChild::spawn(&config, None).await?;
        // The drain has a child handle to reap, with no live worker or group to signal.
        backend.group = None;
        assert!(backend.child.wait().await?.success());

        let driver = RecoveryDriver::new(
            &[],
            Vec::new(),
            Vec::new(),
            FamilyContext::unconfigured(),
            RecoveryProgress::new(),
            RunMode::Standalone,
            0,
        );
        let supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
            .with_recovery(Arc::new(driver));
        let mut pulse = Pulse::new(&supervisor);

        let row = shared();
        row.mark_recovery_pending();
        let (reply_observed, observed) = tokio::sync::oneshot::channel();
        let in_flight = Box::pin(async {
            // The readiness reply writes the same row while the drain owns the exchange.
            row.mark_recovery_ready();
            reply_observed
                .send(())
                .expect("the test holds the receiver");
            std::future::pending().await
        });
        supervisor
            .drain_uncommitted_start(&mut backend, Some(in_flight), &mut pulse)
            .await?;
        observed
            .await
            .expect("the drain polled the readiness reply");

        let (_signal, mut shutdown) = watch::channel(false);
        let mut requests = supervisor.stop_requests.try_lock()?;
        let backoff = pulse.back_off(crash_delay(0), &mut shutdown, &mut requests);
        tokio::pin!(backoff);
        tokio::select! { biased;
            _ = &mut backoff => panic!("the crash backoff ended immediately"),
            () = std::future::ready(()) => {}
        }
        let progress: Value = serde_json::from_slice(&row.body())?;
        assert_eq!(
            progress["restart_recovery_pending"],
            json!(true),
            "no worker is ready during crash backoff"
        );
        Ok(())
    }
}
