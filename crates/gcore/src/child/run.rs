//! One-shot execution: launch a child, feed it, capture its output within caps and stop its whole
//! tree on a deadline, a cancel or a dropped future.
//!
//! The engine is runtime-independent. Output readers, the exit watcher and every stop run on
//! their own OS threads, so a dropped `run` future or a shut-down Tokio runtime never strands a
//! tree: the cleanup duty moves to a detached thread that continues the current ladder.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, oneshot};

use super::cleanup::{Output, Retained, finish_readers};
use super::owned::{OwnedChild, OwnerLoss, StdioSpec, Watchdog};
use super::staged::run_shared;
use super::{EnvPolicy, ProviderEnvironment, compose_env};

mod error;

pub use error::{ChildError, SpawnFailure};

/// The default reap budget of [`StopLadder::immediate_force`].
const DEFAULT_REAP: Duration = Duration::from_secs(1);

/// A literal launch: program, arguments, admitted working directory, environment and stop ladder.
pub struct ChildSpec<'a> {
    pub(super) program: OsString,
    pub(super) args: Vec<OsString>,
    pub(super) cwd: PathBuf,
    #[cfg(unix)]
    pub(super) cwd_handle: Option<Arc<std::fs::File>>,
    base: ProviderEnvironment,
    policy: EnvPolicy<'a>,
    pub(super) ladder: StopLadder,
    /// Standard input, output and error of an owned child; `run` keeps its own streams.
    pub(super) stdio: [StdioSpec; 3],
    pub(super) batch_file: bool,
}

impl<'a> ChildSpec<'a> {
    /// A child with no arguments, an empty environment, [`StopLadder::immediate_force`] and null
    /// streams.
    pub fn new(program: impl Into<OsString>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            #[cfg(unix)]
            cwd_handle: None,
            base: ProviderEnvironment::new(),
            policy: EnvPolicy::Clear {
                allow: &[],
                overlay: ProviderEnvironment::new(),
            },
            ladder: StopLadder::immediate_force(DEFAULT_REAP),
            stdio: [StdioSpec::Null, StdioSpec::Null, StdioSpec::Null],
            batch_file: false,
        }
    }

    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// The approved base snapshot and the policy that scopes it.
    #[must_use]
    pub fn env(mut self, base: ProviderEnvironment, policy: EnvPolicy<'a>) -> Self {
        self.base = base;
        self.policy = policy;
        self
    }

    #[must_use]
    pub fn stop(mut self, ladder: StopLadder) -> Self {
        self.ladder = ladder;
        self
    }

    /// An owned child's standard input.
    #[must_use]
    pub fn stdin(mut self, mode: StdioSpec) -> Self {
        self.stdio[0] = mode;
        self
    }

    /// An owned child's standard output.
    #[must_use]
    pub fn stdout(mut self, mode: StdioSpec) -> Self {
        self.stdio[1] = mode;
        self
    }

    /// An owned child's standard error.
    #[must_use]
    pub fn stderr(mut self, mode: StdioSpec) -> Self {
        self.stdio[2] = mode;
        self
    }

    /// On Windows, lets a `.bat` or `.cmd` program run through `cmd.exe` with std's batch
    /// quoting, which refuses an argument it cannot pass safely (a line break). Every other
    /// launch refuses such a program with [`ChildError::InvalidSpec`]. No effect elsewhere.
    #[must_use]
    pub fn batch_file(mut self, allowed: bool) -> Self {
        self.batch_file = allowed;
        self
    }

    /// The exact environment the child runs with.
    pub(super) fn environment(&self) -> ProviderEnvironment {
        compose_env(&self.base, &self.policy)
    }
}

impl fmt::Debug for ChildSpec<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Program, arguments, paths and environment stay out of diagnostics.
        formatter
            .debug_struct("ChildSpec")
            .field("ladder", &self.ladder)
            .finish_non_exhaustive()
    }
}

/// How an owned tree is stopped once its deadline passes, it is cancelled or its run is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopLadder {
    pub(super) term_grace: Option<Duration>,
    pub(super) force_grace: Duration,
}

impl StopLadder {
    /// Force the tree at once, with no cooperative stage, and wait `reap_budget` for it.
    pub fn immediate_force(reap_budget: Duration) -> Self {
        Self {
            term_grace: None,
            force_grace: reap_budget,
        }
    }

    /// Ask the tree to stop, wait `term_grace`, then force it and wait `force_grace`.
    pub fn graceful(term_grace: Duration, force_grace: Duration) -> Self {
        Self {
            term_grace: Some(term_grace),
            force_grace,
        }
    }

    /// Nothing before the caller's deadline; at the deadline force the tree and wait
    /// `reap_budget`.
    pub fn force_at_deadline(reap_budget: Duration) -> Self {
        Self::immediate_force(reap_budget)
    }
}

/// What to keep of one output stream. Totals always count every byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Head(usize),
    Tail(usize),
    Uncapped,
}

/// When a run that was not stopped ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderExit {
    /// At the leader's exit, without waiting for output a descendant still holds (POSIX spool
    /// files; Windows follows `AwaitEof`).
    Return,
    /// When the leader has exited and both output pipes reached their end.
    AwaitEof,
}

/// One run: the child, its optional input bytes and the capture policy.
pub struct RunSpec<'a> {
    pub child: ChildSpec<'a>,
    /// Bytes written to the child's stdin before it is closed; `None` gives a null stdin.
    pub stdin: Option<Vec<u8>>,
    pub stdout: Capture,
    pub stderr: Capture,
    pub leader_exit: LeaderExit,
}

#[cfg(unix)]
impl RunSpec<'_> {
    /// Require an absolute program and start in the held directory after checking its path.
    pub fn with_working_directory(mut self, directory: Arc<std::fs::File>) -> Self {
        self.child.cwd_handle = Some(directory);
        self
    }
}

/// A cancellation shared between a run and the code that may stop it.
#[derive(Clone, Default)]
pub struct CancelSignal(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    pub(super) async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// The bytes kept from each stream, every byte's count, and any read failure.
#[derive(Debug, Default)]
pub struct Captured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_total: u64,
    pub stderr_total: u64,
    pub io: Option<ChildError>,
}

/// What became of the owned tree when the run returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    /// The leader is reaped and the owned tree is gone.
    Confirmed,
    /// The leader is reaped; its tree was not signalled (a successful `Return`).
    LeaderOnly,
    /// A budget expired; the reap duty continues on a detached thread.
    Unconfirmed,
}

#[derive(Debug)]
pub enum RunOutcome {
    Exited {
        code: i32,
        capture: Captured,
        cleanup: Cleanup,
    },
    Signaled {
        signal: i32,
        capture: Captured,
        cleanup: Cleanup,
    },
    TimedOut {
        capture: Captured,
        cleanup: Cleanup,
    },
    Cancelled {
        capture: Captured,
        cleanup: Cleanup,
    },
    StageUnmet {
        cause: super::StageCause,
        capture: Captured,
        cleanup: Cleanup,
    },
    SpawnFailed(ChildError),
}

/// Run `spec` to its end, its deadline or its cancellation. A cancel already set, or a deadline
/// already past, launches nothing.
pub async fn run(spec: RunSpec<'_>, deadline: Instant, cancel: CancelSignal) -> RunOutcome {
    run_shared(spec, None, deadline, cancel, None).await
}

/// Require the full stdin write to succeed before reporting a zero exit as success.
/// An unread payload that fits in the pipe buffer is indistinguishable from a read one.
pub async fn run_with_checked_stdin(
    spec: RunSpec<'_>,
    deadline: Instant,
    cancel: CancelSignal,
) -> Result<RunOutcome, std::io::ErrorKind> {
    let (sent, received) = tokio::sync::oneshot::channel();
    let outcome = run_shared(spec, None, deadline, cancel.clone(), Some(sent)).await;
    let RunOutcome::Exited {
        code: 0,
        capture,
        cleanup,
    } = outcome
    else {
        return Ok(outcome);
    };
    tokio::select! {
        biased;
        result = received => {
            result.unwrap_or(Err(std::io::ErrorKind::Other))?;
            Ok(RunOutcome::Exited { code: 0, capture, cleanup })
        }
        () = cancel.cancelled() => Ok(RunOutcome::Cancelled { capture, cleanup }),
        () = tokio::time::sleep_until(deadline.into()) => {
            Ok(RunOutcome::TimedOut { capture, cleanup })
        }
    }
}

/// Resolves once the leader has exited and, unless the run returns at exit, both output
/// streams reached their end.
pub(super) async fn finished(
    exited: oneshot::Receiver<()>,
    stdout: &Retained,
    stderr: &Retained,
    return_at_exit: bool,
) {
    // A closed sender means the watcher could not wait; the stop ladder then owns the tree.
    if exited.await.is_err() {
        return std::future::pending().await;
    }
    if !return_at_exit {
        tokio::join!(stdout.ended(), stderr.ended());
    }
}

pub(super) fn exited_outcome(
    status: Option<ExitStatus>,
    capture: Captured,
    cleanup: Cleanup,
) -> RunOutcome {
    match status.and_then(|status| exit_code(&status)) {
        Some(Ok(code)) => RunOutcome::Exited {
            code,
            capture,
            cleanup,
        },
        Some(Err(signal)) => RunOutcome::Signaled {
            signal,
            capture,
            cleanup,
        },
        None => RunOutcome::Exited {
            code: -1,
            capture,
            cleanup: Cleanup::Unconfirmed,
        },
    }
}

/// `Ok(code)` for an exit, `Err(signal)` for a signal death.
fn exit_code(status: &ExitStatus) -> Option<Result<i32, i32>> {
    if let Some(code) = status.code() {
        return Some(Ok(code));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(Err)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Run `spec` on a dedicated OS thread with its own current-thread runtime and wait for the
/// outcome. It never calls `block_on` on the calling thread, so it returns even when called
/// from a runtime worker (blocking that worker meanwhile).
pub fn run_blocking(spec: RunSpec<'_>, deadline: Instant) -> RunOutcome {
    run_blocking_cancellable(spec, deadline, CancelSignal::new(), None)
}

/// A synchronous worker can share its stop with the child and, for a managed
/// executable, require a watchdog that survives the worker's process.
pub fn run_blocking_cancellable(
    spec: RunSpec<'_>,
    deadline: Instant,
    cancel: CancelSignal,
    watchdog: Option<Watchdog>,
) -> RunOutcome {
    std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => match watchdog {
                    Some(watchdog) => {
                        runtime.block_on(run_watched(spec, deadline, cancel, watchdog))
                    }
                    None => runtime.block_on(run(spec, deadline, cancel)),
                },
                Err(_) => RunOutcome::SpawnFailed(ChildError::LaunchFailed),
            }
        });
        runner
            .join()
            .unwrap_or(RunOutcome::SpawnFailed(ChildError::LaunchFailed))
    })
}

/// The watchdog mirrors the provider status. Drain the two bounded streams
/// alongside it and wait for its reap duty even after a successful stop.
async fn run_watched(
    spec: RunSpec<'_>,
    deadline: Instant,
    cancel: CancelSignal,
    watchdog: Watchdog,
) -> RunOutcome {
    if spec.stdin.is_some() || !matches!(spec.leader_exit, LeaderExit::AwaitEof) {
        return RunOutcome::SpawnFailed(ChildError::InvalidSpec);
    }
    let ladder = spec.child.ladder;
    let launch = spec
        .child
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Piped)
        .stderr(StdioSpec::Piped);
    let mut child = tokio::select! {
        biased;
        () = cancel.cancelled() => return RunOutcome::Cancelled {
            capture: Captured::default(), cleanup: Cleanup::Confirmed,
        },
        () = tokio::time::sleep_until(deadline.into()) => return RunOutcome::TimedOut {
            capture: Captured::default(), cleanup: Cleanup::Confirmed,
        },
        result = OwnedChild::spawn(launch, OwnerLoss::ReapTree { watchdog }) => match result {
            Ok(child) => child,
            Err(error) => return RunOutcome::SpawnFailed(error),
        },
    };
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    #[cfg(unix)]
    let pipes = (
        stdout.and_then(|pipe| pipe.into_owned_fd().ok()),
        stderr.and_then(|pipe| pipe.into_owned_fd().ok()),
    );
    #[cfg(windows)]
    let pipes = (
        stdout.and_then(|pipe| pipe.into_owned_handle().ok()),
        stderr.and_then(|pipe| pipe.into_owned_handle().ok()),
    );
    let (Some(stdout), Some(stderr)) = pipes else {
        let _ = child.stop(ladder).await;
        let _ = child.wait().await;
        return RunOutcome::SpawnFailed(ChildError::IoFailed);
    };
    let stdout = Retained::start(Output::Pipe(stdout.into()), spec.stdout, None);
    let stderr = Retained::start(Output::Pipe(stderr.into()), spec.stderr, None);
    let finished = async {
        let (status, (), ()) = tokio::join!(child.wait(), stdout.ended(), stderr.ended());
        status
    };
    let cancelled = tokio::select! {
        biased;
        () = cancel.cancelled() => true,
        () = tokio::time::sleep_until(deadline.into()) => false,
        status = finished => {
            let capture = finish_readers(&stdout, &stderr, Duration::ZERO).await;
            return exited_outcome(status.ok(), capture, Cleanup::Confirmed);
        }
    };
    let stopped = child.stop(ladder).await;
    let reaped = child.wait().await;
    let cleanup = if stopped.is_ok() && reaped.is_ok() {
        Cleanup::Confirmed
    } else {
        Cleanup::Unconfirmed
    };
    let capture = finish_readers(&stdout, &stderr, ladder.force_grace).await;
    if cancelled {
        RunOutcome::Cancelled { capture, cleanup }
    } else {
        RunOutcome::TimedOut { capture, cleanup }
    }
}
