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

use super::cleanup::{Duty, Retained, Streams, finish_readers};
use super::owned::StdioSpec;
use super::platform::OneShot;
use super::{EnvPolicy, ProviderEnvironment, compose_env};

/// The default reap budget of [`StopLadder::immediate_force`].
const DEFAULT_REAP: Duration = Duration::from_secs(1);

/// A literal launch: program, arguments, admitted working directory, environment and stop ladder.
pub struct ChildSpec<'a> {
    pub(super) program: OsString,
    pub(super) args: Vec<OsString>,
    pub(super) cwd: PathBuf,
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

    async fn cancelled(&self) {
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

/// A fixed failure class. Its text never carries a path, argument or environment value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildError {
    ExecutableNotFound,
    CwdNotFound,
    InvalidSpec,
    LaunchFailed,
    AdmissionRefused,
    MalformedFrame,
    FrameTooLarge,
    UnsupportedVersion,
    ContainmentFailed,
    IoFailed,
    CleanupFailed,
}

impl fmt::Display for ChildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ExecutableNotFound => "the child executable was not found",
            Self::CwdNotFound => "the child working directory was not found",
            Self::InvalidSpec => "the child launch specification is invalid",
            Self::LaunchFailed => "the child could not be launched",
            Self::AdmissionRefused => "the child watchdog refused its peer",
            Self::MalformedFrame => "the child watchdog received a malformed frame",
            Self::FrameTooLarge => "the child watchdog frame exceeds its limit",
            Self::UnsupportedVersion => "the child watchdog protocol version is unsupported",
            Self::ContainmentFailed => "the child could not be contained",
            Self::IoFailed => "the child's standard streams failed",
            Self::CleanupFailed => "the child tree could not be confirmed stopped",
        })
    }
}

impl std::error::Error for ChildError {}

/// A failed launch: its class, and the OS error number of the failed step when it had one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnFailure {
    pub error: ChildError,
    pub os: Option<i32>,
}

impl From<ChildError> for SpawnFailure {
    fn from(error: ChildError) -> Self {
        Self { error, os: None }
    }
}

impl From<SpawnFailure> for ChildError {
    fn from(failure: SpawnFailure) -> Self {
        failure.error
    }
}

/// How the wait for the child ended.
enum Ending {
    Finished,
    TimedOut,
    Cancelled,
}

/// Run `spec` to its end, its deadline or its cancellation. A cancel already set, or a deadline
/// already past, launches nothing.
pub async fn run(spec: RunSpec<'_>, deadline: Instant, cancel: CancelSignal) -> RunOutcome {
    if cancel.is_cancelled() {
        return RunOutcome::Cancelled {
            capture: Captured::default(),
            cleanup: Cleanup::Confirmed,
        };
    }
    if Instant::now() >= deadline {
        return RunOutcome::TimedOut {
            capture: Captured::default(),
            cleanup: Cleanup::Confirmed,
        };
    }
    let return_at_exit = matches!(spec.leader_exit, LeaderExit::Return) && cfg!(unix);
    let (tree, streams) = match OneShot::spawn(&spec, return_at_exit) {
        Ok(launched) => launched,
        Err(error) => return RunOutcome::SpawnFailed(error),
    };
    let ladder = spec.child.ladder;
    let mut duty = Duty::new(tree, ladder);
    let Streams {
        stdin,
        stdout,
        stderr,
    } = streams;
    if let (Some(bytes), Some(input)) = (spec.stdin, stdin) {
        Streams::feed(input, bytes);
    }
    let stdout = Retained::start(stdout, spec.stdout);
    let stderr = Retained::start(stderr, spec.stderr);
    let exited = duty.exit_watch();

    let ending = tokio::select! {
        () = finished(exited, &stdout, &stderr, return_at_exit) => Ending::Finished,
        () = tokio::time::sleep_until(deadline.into()) => Ending::TimedOut,
        () = cancel.cancelled() => Ending::Cancelled,
    };
    match ending {
        Ending::Finished => {
            let (status, cleanup) = duty.release(!return_at_exit);
            let capture = finish_readers(&stdout, &stderr, Duration::ZERO).await;
            exited_outcome(status, capture, cleanup)
        }
        Ending::TimedOut | Ending::Cancelled => {
            let cleanup = duty.stop().await;
            let capture = finish_readers(&stdout, &stderr, ladder.force_grace).await;
            if matches!(ending, Ending::Cancelled) {
                RunOutcome::Cancelled { capture, cleanup }
            } else {
                RunOutcome::TimedOut { capture, cleanup }
            }
        }
    }
}

/// Resolves once the leader has exited and, unless the run returns at exit, both output
/// streams reached their end.
async fn finished(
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

fn exited_outcome(status: Option<ExitStatus>, capture: Captured, cleanup: Cleanup) -> RunOutcome {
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
    std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(run(spec, deadline, CancelSignal::new())),
                Err(_) => RunOutcome::SpawnFailed(ChildError::LaunchFailed),
            }
        });
        runner
            .join()
            .unwrap_or(RunOutcome::SpawnFailed(ChildError::LaunchFailed))
    })
}
