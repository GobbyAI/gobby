//! One ownership lifetime of the backend supervisor: the lease, the startup gate, the
//! admission under the lifetime's write fence, the supervision and the release.

use anyhow::{Context, Result};
use gobby_core::write_fence::WriteFence;
use tokio::{
    sync::watch,
    time::{Instant, timeout_at},
};

use super::monitor::Pulse;
use super::{BackendStatus, BackendSupervisor, SupervisorExit, shutdown_signal};
use crate::lease::{LeaseLoss, LeaseState};
use crate::lifecycle::stop::budget::{StopBudget, T1_JOBS, TEARDOWN};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::gate::GateError;
use crate::startup::progress::shared;

impl BackendSupervisor {
    /// Run one ownership lifetime. Refused instances never acquire or spawn again.
    /// Dropping/cancelling this future kills its child and closes the liveness writer.
    ///
    /// With a startup gate and a held lease, the gate runs after the entry heartbeat, on the
    /// lease's own session, then a second heartbeat runs before the lease's work starts. A
    /// lease lost in either is standby; a gate failure starts nothing and is the lifetime's
    /// error; a stop during the gate is a stop.
    ///
    /// The lifetime's start and end each retire the stop control's admission, so a lifecycle
    /// claim admitted under another lifetime commits nothing in this one, and its end drops
    /// an admitted stop it left queued.
    pub async fn run(&mut self, shutdown: watch::Receiver<bool>) -> Result<SupervisorExit> {
        self.run_admitting(shutdown, async |_| Ok(())).await
    }

    /// [`Self::run`] with the lifetime's admission: `admit` starts the lease's services under
    /// the write fence the lifetime holds, once the gate and the lease recheck pass and before
    /// the lease work. A failed admission is the lifetime's error and still releases the lease.
    pub async fn run_admitting(
        &mut self,
        shutdown: watch::Receiver<bool>,
        admit: impl AsyncFnOnce(Option<WriteFence>) -> Result<()>,
    ) -> Result<SupervisorExit> {
        self.stop.retire_admission();
        let exit = self.run_lifetime(shutdown, admit).await;
        match self.stop_requests.try_lock() {
            Ok(mut requests) => requests.end_lifetime(),
            Err(_) => self.stop.retire_admission(),
        }
        exit
    }

    async fn run_lifetime(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
        admit: impl AsyncFnOnce(Option<WriteFence>) -> Result<()>,
    ) -> Result<SupervisorExit> {
        if matches!(*self.state.borrow(), BackendStatus::Refused { .. }) {
            return Ok(SupervisorExit::Refused);
        }
        if self.pid_claim.is_none() {
            return Ok(SupervisorExit::Stopped);
        }
        // A lifetime the gate ended before any lease work started: its exit, which skips the
        // supervision and the lease work's end and goes straight to the release below.
        let mut gated: Option<Result<SupervisorExit>> = None;
        let mut gate_stop = None;
        if let Some(lease) = &self.lease {
            let mut guard = self.lock_lease(lease, self.config.lease_lock_limit).await?;
            if let Err(error) = guard.heartbeat().await {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    class = %crate::lease::failure_class(&error),
                    "backend lease not held at lifetime start"
                );
                let standby = Ok(SupervisorExit::Standby);
                if let Some(driver) = self.recovery_driver() {
                    driver.after_lifetime(&standby, &**shared());
                }
                return standby;
            }
            let loss = guard.loss();
            self.stop.bind_lease(loss.watch());
            if let Some(gate) = self.gate.clone() {
                let mut requests = self
                    .stop_requests
                    .try_lock()
                    .context("another supervise loop holds the stop requests")?;
                // A stop drops the gate, which ends its transaction and the lease session together.
                let ran = tokio::select! { biased;
                    Some(stop) = requests.recv(), if self.mode == RunnerMode::Rust => {
                        gate_stop = Some(stop);
                        None
                    }
                    _ = shutdown_signal(&mut shutdown) => {
                        if self.mode == RunnerMode::Rust {
                            gate_stop = Some(self.signal_stop(&mut requests).await);
                        }
                        None
                    }
                    ran = gate.run(&mut guard) => Some(ran),
                };
                match ran {
                    None => gated = Some(Ok(SupervisorExit::Stopped)),
                    Some(Err(GateError::LeaseLost(reason))) => {
                        tracing::warn!(
                            target: "gobby.lifecycle",
                            "backend lease lost during the startup gate: {reason}"
                        );
                        return Ok(SupervisorExit::Standby);
                    }
                    Some(Err(GateError::Failed(reason))) => {
                        gated = Some(Err(anyhow::Error::msg(reason)));
                    }
                    Some(Ok(())) => {
                        // The lease must still be held after the gate commits, before admission.
                        if let Err(error) = guard.heartbeat().await {
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                class = %crate::lease::failure_class(&error),
                                "backend lease lost after the startup gate"
                            );
                            return Ok(SupervisorExit::Standby);
                        }
                    }
                }
            }
            let fence = guard.write_fence();
            // A held lease admits only under its fence; a gated lifetime admits nothing.
            if fence.is_none() && gated.is_none() {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "backend lease holds no authority at admission"
                );
                return Ok(SupervisorExit::Standby);
            }
            drop(guard);
            self.fence = fence;
            self.loss = Some(loss);
        } else {
            self.fence = None;
        }
        if gated.is_none() {
            // Either failure is the lifetime's error and still reaches the release below.
            let admitted = match admit(self.fence.clone()).await {
                Ok(()) => {
                    self.start_serving_chat();
                    if let Some(control) = &self.pipeline {
                        control.start_serving();
                    }
                    self.start_lease_work().await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = admitted {
                gated = Some(Err(error));
            }
        }
        let result = if let Some(result) = gated {
            if let Some(stop) = gate_stop {
                let mut pulse = Pulse::new(self);
                let exit = self.end_without_worker(stop, &mut pulse).await;
                self.settle_pulse(&mut pulse, None).await;
                Ok(exit)
            } else {
                // A failure starting lease work can occur after serving has been admitted.
                let mut pulse = Pulse::new(self);
                pulse
                    .through(None, self.retire_serving_runtimes(None, false))
                    .await;
                self.settle_pulse(&mut pulse, None).await;
                result
            }
        } else {
            let mut pulse = Pulse::new(self);
            let result = self.supervise(&mut shutdown, &mut pulse).await;
            let exit = result.as_ref().ok().copied();
            // A successful worker-only restart stays inside supervise. Other exits retire the
            // serving runtimes while this lifetime still owns the fence.
            let budget = *self.stop.exit_intent().borrow();
            pulse
                .through(
                    exit,
                    self.retire_serving_runtimes(budget, exit == Some(SupervisorExit::LeaseLost)),
                )
                .await;
            // A committed stop that did not respawn cuts the periodic work under its budget,
            // before any teardown is awaited.
            self.cut_on_exit(exit);
            // Clear the worker's readiness before draining the lease's periodic and exchange work.
            if let Some(driver) = self.recovery_driver() {
                pulse
                    .through(
                        exit,
                        driver.note_child_exited_after_commits(
                            &**shared(),
                            tokio::time::Instant::now()
                                + crate::lifecycle::stop::budget::TEARDOWN_END,
                        ),
                    )
                    .await;
            }
            // The lease keeps its heartbeat through the end, so a loss during the end is published.
            let cut_end = pulse.through(exit, self.end_lease_work(exit)).await;
            // No heartbeat is left in flight past this point, on any exit; a cut's T1 end
            // bounds the settle as it bounded the join.
            self.settle_pulse(&mut pulse, cut_end).await;
            result
        };
        self.finish_serving_chat().await;
        if let Some(driver) = self.recovery_driver() {
            driver.after_lifetime(&result, &**shared());
        }
        // Nothing verifies the lease from here to its release, so the watch must not read Active
        // through the release's lock wait. A terminal restart keeps the lease, and its watch.
        if !matches!(result, Ok(SupervisorExit::RestartTerminals))
            && let Some(loss) = &self.loss
        {
            loss.publish();
        }
        // release takes the dedicated connection before awaiting, so failures and
        // cancellation cannot retain the advisory lock. Keep the machine claim
        // through lease loss and sticky refusal; release it on stop or error.
        if !matches!(
            result,
            Ok(SupervisorExit::Refused
                | SupervisorExit::LeaseLost
                | SupervisorExit::RestartTerminals)
        ) {
            self.release_machine_claim();
            self.state.send_replace(BackendStatus::Stopped);
        }
        let release = match result {
            Ok(SupervisorExit::RestartTerminals) => Ok(()),
            _ => self.release_lease().await,
        };
        self.release_parked_handoff_guard().await;
        match result {
            Err(error) => {
                if let Err(release_error) = release {
                    tracing::warn!(target: "gobby.lifecycle", "lease release: {release_error:#}");
                }
                Err(error)
            }
            Ok(outcome) => {
                release?;
                Ok(outcome)
            }
        }
    }

    pub(super) async fn retire_serving_runtimes(
        &self,
        budget: Option<StopBudget>,
        lease_lost: bool,
    ) {
        tokio::join!(
            self.retire_serving_pipeline(budget, lease_lost),
            self.retire_serving_chat(budget, lease_lost),
        );
    }

    async fn retire_serving_pipeline(&self, budget: Option<StopBudget>, lease_lost: bool) {
        let Some(control) = &self.pipeline else {
            return;
        };
        control.close_admission();
        let deadline = budget
            .unwrap_or_else(|| StopBudget::starting(Instant::now()))
            .teardown
            - TEARDOWN;
        let lease = self.loss.as_ref().map(LeaseLoss::watch);
        let lost = async {
            match lease {
                Some(mut lease) => {
                    let _ = lease.wait_for(|state| *state != LeaseState::Active).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        // Reserve time for cancelled tasks to leave the retiring lifetime.
        if !lease_lost {
            tokio::select! {
                biased;
                () = lost => {}
                outcome = timeout_at(deadline - T1_JOBS, control.stop()) => {
                    if outcome.is_ok() {
                        return;
                    }
                }
            }
        }
        control.abort_admitted();
        if timeout_at(deadline, control.stop()).await.is_err() {
            tracing::warn!(target: "gobby.lifecycle", "pipeline drain reached its serving deadline");
        }
    }
}
