//! Unix worker round supervision, from spawn through exit and backoff.

use super::{
    BackendChild, BackendStatus, BackendSupervisor, SupervisorExit, child, crash_delay, group_exit,
    handshake::StartNext,
    monitor::{BetweenWorkers, Pulse},
    shutdown_requested, shutdown_signal,
    stop::{RetireEnd, StopEnd},
};
use crate::family_start::{Disposition, disposition};
#[cfg(test)]
use crate::lifecycle::shutdown_intent::ExitReadHold;
use crate::lifecycle::{
    shutdown_intent::{Intent, IntentMarker},
    stop::budget,
    worker_handshake::{GenerationSource, RunnerMode},
};
use crate::startup::progress::shared;
use anyhow::{Context, Result};
use gobby_core::write_fence::WriteFence;
use std::{
    os::unix::process::ExitStatusExt as _,
    process::ExitStatus,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::watch,
    time::{Instant, interval_at},
};

impl BackendSupervisor {
    pub(super) async fn supervise_worker(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        let mut markers =
            IntentMarker::new(&self.config.home).with_hold(self.exit_read_hold.clone());
        let mut retires = (self.lease_work.retires.try_lock())
            .context("another supervise loop holds the Retire channel")?;
        let mut requests = (self.stop_requests.try_lock())
            .context("another supervise loop holds the stop requests")?;
        let mut crashes = 0u32;
        'spawn: loop {
            match pulse.prove_before_spawn(shutdown, &mut requests).await {
                BetweenWorkers::Done(()) => {}
                BetweenWorkers::Respawn => {
                    crashes = 0;
                    continue;
                }
                BetweenWorkers::Exit(exit) => return Ok(exit),
            }
            markers.before_spawn().await?;
            // The round is captured before the spawn, and the row goes pending with it. The
            // pre-spawn steps and each family's `before_spawn` then run with no worker alive.
            if let Some(driver) = self.recovery_driver() {
                driver.begin_round(&**shared());
                let ran = match pulse
                    .between_workers(shutdown, &mut requests, driver.run_pre_spawn())
                    .await
                {
                    BetweenWorkers::Done(ran) => ran,
                    BetweenWorkers::Respawn => {
                        crashes = 0;
                        continue;
                    }
                    BetweenWorkers::Exit(exit) => return Ok(exit),
                };
                if let Err(failure) = ran {
                    match disposition(&failure) {
                        Disposition::Exit => {
                            // A relaunch could clear it: the crash backoff, no child this round.
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                "pre-spawn recovery step failed: {}: {}",
                                failure.family,
                                failure.message
                            );
                            let delay = crash_delay(crashes);
                            crashes = crashes.saturating_add(1);
                            self.state.send_replace(BackendStatus::Backoff { delay });
                            if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        Disposition::Refuse { reason } => {
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                "pre-spawn recovery step refused the start: {reason}"
                            );
                            self.refuse(reason);
                            return Ok(SupervisorExit::Refused);
                        }
                    }
                }
            }
            // Settle any heartbeat still in flight and check for a queued stop before spawning.
            match pulse.prove_before_spawn(shutdown, &mut requests).await {
                BetweenWorkers::Done(()) => {}
                BetweenWorkers::Respawn => {
                    crashes = 0;
                    continue;
                }
                BetweenWorkers::Exit(exit) => return Ok(exit),
            }
            let viewer_epoch = self
                .terminal_focus
                .as_ref()
                .map(|focus| {
                    focus
                        .registry()
                        .map(|registry| registry.epoch())
                        .context("terminal_focus_refill: native viewer registry is unavailable")
                })
                .transpose()?;
            let mut backend = BackendChild::spawn_worker(
                &self.config,
                self.spawn_generations(),
                self.spawn_epoch(),
                viewer_epoch,
            )
            .await?;
            #[cfg(test)]
            if let Some(ExitReadHold { mut held, parked }) = self.spawn_hold.clone() {
                parked.notify_one();
                let _ = held.wait_for(|held| !*held).await;
            }
            if let Some(driver) = self.recovery_driver() {
                driver.note_spawned();
            }
            let started_at = Instant::now();
            let pid = backend.child.id().context("spawned backend has no PID")?;
            self.state.send_replace(BackendStatus::Starting { pid });
            // A Rust-mode child answers its handshake before the wait loop supervises it.
            if let Some(attachment) = backend.worker.take() {
                match self
                    .supervise_handshake(
                        &mut backend,
                        attachment,
                        shutdown,
                        pulse,
                        &mut requests,
                        &mut markers,
                    )
                    .await?
                {
                    StartNext::Serving => {}
                    StartNext::Exit(exit) => return Ok(exit),
                    StartNext::Aborted => continue,
                    StartNext::Respawn => {
                        crashes = 0;
                        continue;
                    }
                    StartNext::Crash => {
                        let delay = crash_delay(crashes);
                        crashes = crashes.saturating_add(1);
                        self.state.send_replace(BackendStatus::Backoff { delay });
                        if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await {
                            return Ok(exit);
                        }
                        continue;
                    }
                }
            }
            let mut reports = interval_at(
                Instant::now() + self.config.report_interval,
                self.config.report_interval,
            );
            reports.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first intent this backend announced, and when the supervisor first saw it.
            let mut announced: Option<(Intent, Instant)> = None;
            // The leader's exit is observed without reaping it, so its group ID stays reserved
            // while the rest of the group is ended. One wait per spawn, polled across the loop.
            let mut leader_exit = std::pin::pin!(group_exit::leader_exit(i32::try_from(pid)?));
            // Whether the exited worker's admission and generation were already ended.
            let mut fenced = false;
            // `retired_at` is the wall-clock second of a Retire's SIGTERM, when one ended it.
            let (status, reaped, retired_at): (ExitStatus, bool, Option<f64>) = loop {
                tokio::select! { biased;
                    // A committed stop runs its driver to the end inside this arm (Rust mode).
                    Some(stop) = requests.recv(), if self.mode == RunnerMode::Rust => {
                        let ended = self
                            .stop_worker(stop, &mut requests, &mut backend, &mut markers, pulse, None);
                        match ended.await? {
                            StopEnd::Exit(exit) => return Ok(exit),
                            StopEnd::Respawn => {
                                crashes = 0;
                                continue 'spawn;
                            }
                        }
                    }
                    _ = shutdown_signal(shutdown) => {
                        if self.mode == RunnerMode::Python {
                            return self.drain_for_shutdown(&mut backend, &mut markers, pulse).await;
                        }
                        // A Rust-mode signal runs the same driver, as a stop with no marker.
                        let stop = pulse.through(None, self.signal_stop(&mut requests)).await;
                        let ended = self
                            .stop_worker(stop, &mut requests, &mut backend, &mut markers, pulse, None);
                        match ended.await? {
                            StopEnd::Exit(exit) => return Ok(exit),
                            StopEnd::Respawn => {
                                crashes = 0;
                                continue 'spawn;
                            }
                        }
                    }
                    exited = &mut leader_exit => {
                        exited?;
                        fenced = true;
                        // Keep the heartbeat through admission retirement as well as group reap.
                        let end = self.end_exited_worker(&mut backend);
                        break (pulse.through(None, end).await?, false, None);
                    }
                    beaten = pulse.next() => {
                        if let Err(error) = beaten {
                            tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "backend lease lost");
                            if self.mode == RunnerMode::Rust {
                                return self.drain_after_lease_loss(&mut backend, None, pulse).await;
                            }
                            self.reset_admission();
                            // The link is retired before the worker is drained.
                            self.end_generation();
                            self.drain_child(&mut backend, || {}).await?;
                            self.worker_reaped();
                            self.state.send_replace(BackendStatus::Stopped);
                            return Ok(SupervisorExit::LeaseLost);
                        }
                        if announced.is_none() {
                            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
                            if let Some(intent) = pulse.through(None, markers.pending(now)).await? {
                                announced = Some((intent, Instant::now()));
                                // The worker announced its own stop: it gets no further frame.
                                self.stop_generation_frames();
                            }
                        }
                        // A backend that announced its own exit gets the grace to leave on its
                        // own; a lingering one is drained, and its intent is then applied below.
                        if let Some((_, seen)) = announced
                            && seen.elapsed() >= self.config.exit_grace
                        {
                            fenced = true;
                            let drain =
                                self.drain_child(&mut backend, || self.fence_exited_worker());
                            break (pulse.through(None, drain).await?.status, true, None);
                        }
                    }
                    // A Retire for the attached generation drains its worker through the stop
                    // reservation, then takes the exit path below: the marker and shutdown
                    // mappings, or the crash backoff. A stale one, naming a replaced generation,
                    // changes nothing.
                    Some(retire) = retires.recv() => {
                        if self.retire_is_current(retire) {
                            let retired = self
                                .retire_worker(&mut requests, &mut backend, &mut markers, pulse);
                            match retired.await? {
                                RetireEnd::Reaped {
                                    status,
                                    sigterm_wall,
                                } => break (status, true, Some(sigterm_wall)),
                                RetireEnd::Stop(StopEnd::Exit(exit)) => return Ok(exit),
                                RetireEnd::Stop(StopEnd::Respawn) => {
                                    crashes = 0;
                                    continue 'spawn;
                                }
                            }
                        }
                    }
                    _ = reports.tick() => {
                        self.report_wait(
                            pid,
                            started_at,
                            announced.map(|(intent, seen)| (intent, seen.elapsed())),
                        );
                    }
                }
            };
            // The child is reaped, so it no longer holds the supervisor's wait.
            self.wait.send_replace(None);
            if !fenced {
                self.fence_exited_worker();
            }
            if !reaped {
                // The leader may exit while descendants retain sockets or stderr.
                // `wait_and_sweep` ended its group before the reap, including exit 78.
                pulse.through(None, backend.finish_stderr()).await;
            }
            // The leader is reaped and its group is killed: the worker it opened is gone.
            self.worker_reaped();
            if started_at.elapsed() >= Duration::from_secs(30) {
                crashes = 0;
            }
            if status.code() == Some(78) {
                return Ok(self.refuse_on_exit_78());
            }
            // The child is gone: report it down until the next spawn or stop, not starting.
            self.state.send_replace(BackendStatus::Stopped);
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
            // A heartbeat may be in flight here: the read runs beside it, never bare.
            let applied = pulse
                .through(None, markers.after_exit_with_origin(now))
                .await?;
            // The exit path applies a marker however late it came (J8 option A); a Retire's
            // worker could not have read one written after its SIGTERM.
            if let (Some((_, source, written)), Some(sigterm_wall)) = (&applied, retired_at)
                && *written > sigterm_wall
            {
                tracing::warn!(
                    target: "gobby.daemon",
                    "marker arrived after the retire's SIGTERM; the worker shut down without it: \
                     source {source}, written {:.3} s after it",
                    written - sigterm_wall
                );
            }
            let intent = applied.map(|(intent, _, _)| intent);
            if shutdown_requested(shutdown) {
                return Ok(
                    if matches!(
                        intent,
                        Some(Intent::StopTerminals | Intent::RestartTerminals)
                    ) {
                        SupervisorExit::StopTerminals
                    } else {
                        SupervisorExit::Stopped
                    },
                );
            }
            match intent {
                Some(Intent::Stop) => return Ok(SupervisorExit::Stopped),
                Some(Intent::StopTerminals) => return Ok(SupervisorExit::StopTerminals),
                Some(Intent::RestartTerminals) => return Ok(SupervisorExit::RestartTerminals),
                Some(Intent::Restart) => {
                    crashes = 0;
                    continue;
                }
                None => {}
            }
            let delay = crash_delay(crashes);
            crashes = crashes.saturating_add(1);
            self.state.send_replace(BackendStatus::Backoff { delay });
            if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await {
                return Ok(exit);
            }
        }
    }

    /// The generation source for a spawned worker: each spawn draws a generation and runs the
    /// handshake.
    pub(super) fn spawn_generations(&self) -> Option<&GenerationSource> {
        Some(&self.generations)
    }

    /// The fencing epoch a spawned worker launches at: the admitted lifetime's. A hub or
    /// standalone runtime always holds a lease, so only a test supervisor has none; its
    /// worker, which refuses to start without an epoch, launches at a fixture epoch.
    pub(super) fn spawn_epoch(&self) -> Option<i64> {
        let epoch = self.fence.as_ref().map(WriteFence::epoch);
        #[cfg(test)]
        if self.lease.is_none() {
            return epoch.or(Some(1));
        }
        epoch
    }

    /// Drains a child outside a stop: at a shutdown, a lease loss or a lingering announced exit.
    /// Every such drain goes through here. Rust mode waits for the leader up to 28 s from SIGTERM
    /// and always sweeps the group; Python mode keeps its whole `drain_timeout` sleep. `on_exit`
    /// runs once: at the leader's observed exit inside the Rust-mode wait, otherwise once the
    /// leader is reaped.
    pub(super) async fn drain_child(
        &self,
        backend: &mut BackendChild,
        on_exit: impl FnOnce(),
    ) -> Result<child::Drained> {
        match self.mode {
            RunnerMode::Rust => backend.drain_until(budget::from_sigterm, on_exit).await,
            RunnerMode::Python => backend.drain(self.config.drain_timeout, on_exit).await,
        }
    }

    pub(super) fn reset_admission(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.reset_admission();
        }
    }

    /// Ends an exited worker's admission and generation: the row never reports a dead worker's
    /// readiness, and no caller reaches its generation, through any backoff.
    fn fence_exited_worker(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.note_child_exited(&**shared());
        }
        self.end_generation();
    }

    /// Ends a worker whose leader exited on its own. Its admission and generation end at the
    /// observed exit, alongside the group wait; `wait_and_sweep` gives members leaving on their own
    /// the bounded wait before the kill and reaps the leader last, exit 78 included.
    pub(super) async fn end_exited_worker(&self, backend: &mut BackendChild) -> Result<ExitStatus> {
        let retire = async {
            if let Some(driver) = self.recovery_driver() {
                driver
                    .note_child_exited_after_commits(
                        &**shared(),
                        Instant::now() + budget::TEARDOWN_END,
                    )
                    .await;
            }
            self.end_generation();
        };
        let ((), status) = tokio::join!(retire, backend.wait_and_sweep());
        status
    }

    /// Call only after an exit status was read for the round's child.
    pub(super) fn worker_reaped(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.note_worker_reaped();
        }
    }

    /// Drains a child after a shutdown was observed, and returns the exit its intent asks for.
    async fn drain_for_shutdown(
        &self,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        // The generation stays Open through the worker's grace, so the Stop hooks it sends then
        // are forwarded; Python closes its own admission inside that grace. Admission closes at
        // the worker's observed exit inside the grace, otherwise once it is reaped. A drain that
        // fails returns to run, whose note_child_exited closes it.
        // The worker gets no frame once its stop begins; its link stays open through the grace.
        self.stop_generation_frames();
        let pid = backend.child.id();
        // The lease keeps its heartbeat through the drain, as through the pre-release end.
        let drain = self.drain_child(backend, || self.reset_admission());
        let drained = pulse.through(None, drain).await?;
        tracing::info!(
            target: "gobby.lifecycle",
            pid,
            generation = backend.worker_generation(),
            code = ?drained.status.code(),
            signal = ?drained.status.signal(),
            leader_killed = drained.leader_killed,
            "stop drain: worker drained"
        );
        self.worker_reaped();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        if matches!(
            pulse.through(None, markers.after_exit(now)).await?,
            Some(Intent::StopTerminals | Intent::RestartTerminals)
        ) {
            return Ok(SupervisorExit::StopTerminals);
        }
        Ok(SupervisorExit::Stopped)
    }

    /// The exit for a child that ended with status 78, its own refusal. The refusal is sticky. Its
    /// reason is fixed text, because the front door serves it before authentication; what the
    /// child printed is in the daemon log only.
    pub(super) fn refuse_on_exit_78(&self) -> SupervisorExit {
        self.state.send_replace(BackendStatus::Refused {
            reason: "backend exited with status 78; see the daemon log".into(),
        });
        SupervisorExit::Refused
    }

    /// Logs what a live backend is still waited on; called once per report interval.
    fn report_wait(&self, pid: u32, started_at: Instant, announced: Option<(Intent, Duration)>) {
        let elapsed = started_at.elapsed().as_secs();
        let line = match announced {
            None => format!("backend pid {pid} has run {elapsed}s; waiting on its exit"),
            Some((intent, seen)) => format!(
                "backend pid {pid} has run {elapsed}s; waiting on its exit after announced {intent:?} (drains in {}s)",
                self.config.exit_grace.saturating_sub(seen).as_secs()
            ),
        };
        self.report(&line);
        self.record_progress(pid, "backend wait", started_at);
    }
}
