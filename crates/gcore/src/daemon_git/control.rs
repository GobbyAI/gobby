//! Deadline, kill and reap coordination between a caller and its Git worker.
//!
//! Ports `_ProcessControl`, `_execute_worker` and `_await_reap` from
//! `src/gobby/utils/daemon_git.py:177-303,521-611,792-809`. The worker thread owns the
//! child from spawn through reap and enforces the deadline itself, so a blocked caller
//! cannot delay the kill. A caller that gives up only requests the kill; the worker
//! still reaps the leader.

use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::GitOutcome;
use super::spawn::kill_group;

/// Unreaped-child grace after a kill (`daemon_git.py:86`).
const UNREAPED_GRACE: Duration = Duration::from_secs(3);
/// Poll interval while waiting for the leader (`daemon_git.py:87`).
pub(super) const REAP_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Queued,
    Spawning,
    Running,
    Consuming,
    Finished,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Spawning => "spawning",
            Self::Running => "running",
            Self::Consuming => "consuming",
            Self::Finished => "finished",
        }
    }
}

struct State {
    phase: Phase,
    pid: Option<u32>,
    kill_requested: bool,
    spawn_started: Option<Instant>,
    spawn_finished: Option<Instant>,
    kill_started: Option<Instant>,
    timeout_diagnostic: Option<String>,
}

pub(super) struct Control {
    started: Instant,
    deadline: Instant,
    state: Mutex<State>,
}

impl Control {
    pub(super) fn new(timeout: Duration) -> Arc<Self> {
        let started = Instant::now();
        Arc::new(Self {
            started,
            deadline: started + timeout,
            state: Mutex::new(State {
                phase: Phase::Queued,
                pid: None,
                kill_requested: false,
                spawn_started: None,
                spawn_finished: None,
                kill_started: None,
                timeout_diagnostic: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn begin_spawn(&self) {
        let mut state = self.lock();
        state.phase = Phase::Spawning;
        state.spawn_started = Some(Instant::now());
    }

    pub(super) fn attach(&self, pid: u32) {
        let mut state = self.lock();
        state.phase = Phase::Running;
        state.pid = Some(pid);
        state.spawn_finished = Some(Instant::now());
    }

    /// Claim the consumer phase unless the caller already gave up.
    pub(super) fn begin_consuming(&self) -> bool {
        let mut state = self.lock();
        if state.kill_requested {
            return false;
        }
        state.phase = Phase::Consuming;
        true
    }

    pub(super) fn kill_requested(&self) -> bool {
        self.lock().kill_requested
    }

    pub(super) fn request_kill(&self) {
        let mut state = self.lock();
        state.kill_requested = true;
        state.kill_started.get_or_insert_with(Instant::now);
    }

    /// Record the timeout diagnostic once and request the kill, unless already finished.
    pub(super) fn expire(&self) {
        let diagnostic = self.diagnostic(false);
        {
            let mut state = self.lock();
            if state.phase == Phase::Finished {
                return;
            }
            state.timeout_diagnostic.get_or_insert(diagnostic);
        }
        self.request_kill();
    }

    pub(super) fn expire_if_due(&self) {
        if Instant::now() >= self.deadline {
            self.expire();
        }
    }

    pub(super) fn mark_finished(&self) {
        self.expire_if_due();
        self.lock().phase = Phase::Finished;
    }

    pub(super) fn expired_diagnostic(&self) -> Option<String> {
        self.lock().timeout_diagnostic.clone()
    }

    pub(super) fn diagnostic(&self, include_cleanup: bool) -> String {
        let state = self.lock();
        let now = Instant::now();
        let spawn_seconds = state.spawn_started.map_or(0.0, |start| {
            state
                .spawn_finished
                .unwrap_or(now)
                .saturating_duration_since(start)
                .as_secs_f64()
        });
        let running_seconds = state.spawn_finished.map_or(0.0, |finish| {
            state
                .kill_started
                .unwrap_or(now)
                .saturating_duration_since(finish)
                .as_secs_f64()
        });
        let pid = state
            .pid
            .map_or_else(|| "None".to_owned(), |pid| pid.to_string());
        let mut text = format!(
            "phase={} pid={pid} elapsed_seconds={:.3} spawn_seconds={spawn_seconds:.3} running_seconds={running_seconds:.3}",
            state.phase.as_str(),
            now.saturating_duration_since(self.started).as_secs_f64(),
        );
        if include_cleanup {
            let cleanup = state.kill_started.map_or(0.0, |start| {
                now.saturating_duration_since(start).as_secs_f64()
            });
            text.push_str(&format!(" cleanup_seconds={cleanup:.3}"));
        }
        text
    }

    /// Wait for the leader, enforcing the deadline and any kill request, then reap it.
    ///
    /// The leader is reaped only once `drained` holds, as `communicate` reads its pipes
    /// to EOF before it waits (`daemon_git.py:640`). Until then the unreaped leader
    /// keeps the group's id, so a kill still reaches every descendant holding a pipe.
    pub(super) fn supervise(
        &self,
        child: &mut Child,
        drained: impl Fn() -> bool,
    ) -> std::io::Result<ExitStatus> {
        let mut killed = false;
        loop {
            self.expire_if_due();
            if !killed && self.kill_requested() {
                kill_group(child);
                killed = true;
            }
            if drained()
                && let Some(status) = child.try_wait()?
            {
                return Ok(status);
            }
            std::thread::sleep(REAP_POLL);
        }
    }
}

/// Requests the kill when the caller's future is dropped before the worker reports.
pub(super) struct CancelGuard(pub(super) Option<Arc<Control>>);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(control) = self.0.take() {
            control.request_kill();
        }
    }
}

/// Await the worker's report and map an expired deadline to Python's timeout result.
pub(super) async fn finish<T>(
    control: &Arc<Control>,
    timeout: Duration,
    report: oneshot::Receiver<T>,
    cancel_on_drop: bool,
) -> Result<T, GitOutcome> {
    let mut guard = CancelGuard(cancel_on_drop.then(|| Arc::clone(control)));
    let mut report = report;
    let until_deadline = control.deadline.saturating_duration_since(Instant::now());
    let received = match tokio::time::timeout(until_deadline, &mut report).await {
        Ok(received) => Ok(received),
        Err(_) => {
            // The deadline timer (`daemon_git.py:534`): expire here, because the worker
            // may still be blocked in spawn and cannot record its own phase.
            control.expire();
            tokio::time::timeout(UNREAPED_GRACE, report).await
        }
    };
    guard.0 = None;
    match received {
        Ok(Ok(value)) => match control.expired_diagnostic() {
            None => Ok(value),
            Some(diagnostic) => {
                let cleanup = control.diagnostic(true);
                let cleanup = cleanup
                    .rsplit_once(" cleanup_seconds=")
                    .map_or("0.000", |(_, tail)| tail);
                Err(GitOutcome::TimedOut {
                    timeout,
                    stderr: format!("Git timed out: {diagnostic} cleanup_seconds={cleanup}"),
                })
            }
        },
        // The worker panicked before reporting; it no longer owns a child.
        Ok(Err(_)) => Err(GitOutcome::SpawnFailed(super::SpawnFailure::Os(
            "Git worker stopped without a result".into(),
        ))),
        Err(_) => {
            // The child survived its kill past the grace; the worker keeps reaping it.
            control.expire();
            Err(GitOutcome::TimedOut {
                timeout,
                stderr: format!(
                    "Git child did not exit after its kill: {}",
                    control.diagnostic(true)
                ),
            })
        }
    }
}
