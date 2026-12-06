//! What the child-tree reds run against: the public environment and lookup entry, and the
//! prior one-shot launch behavior until the shared engine replaces it.

pub use gobby_core::child::{
    BASE_ENV_ALLOW, EnvPolicy, KeyCase, LookupMode, ProviderEnvironment, compose_env,
    compose_env_with, is_drive_relative, resolve_executable,
};

// The one-shot half: the closest behavior before the shared engine existed, a plain Tokio child.
// It composes the environment as above, pipes stdout and stderr, keeps every byte until the end,
// and on a deadline or a cancel kills the leader alone: no group, no TERM stage, no tracking,
// no SIGXFSZ reset, one launch-failure class, and a dropped future leaves the child running.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct ChildSpec<'a> {
    program: OsString,
    args: Vec<OsString>,
    cwd: PathBuf,
    base: ProviderEnvironment,
    policy: EnvPolicy<'a>,
}

impl<'a> ChildSpec<'a> {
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
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    #[expect(
        dead_code,
        reason = "pinned builder name; the one-shot reds keep the empty default"
    )]
    pub fn env(mut self, base: ProviderEnvironment, policy: EnvPolicy<'a>) -> Self {
        self.base = base;
        self.policy = policy;
        self
    }

    pub fn stop(self, _ladder: StopLadder) -> Self {
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopLadder;

impl StopLadder {
    pub fn immediate_force(_reap_budget: Duration) -> Self {
        Self
    }
    pub fn graceful(_term_grace: Duration, _force_grace: Duration) -> Self {
        Self
    }
    pub fn force_at_deadline(_reap_budget: Duration) -> Self {
        Self
    }
}

#[expect(
    dead_code,
    reason = "the prior launch kept every byte; the caps are the pinned names"
)]
pub enum Capture {
    Head(usize),
    Tail(usize),
    Uncapped,
}

pub enum LeaderExit {
    Return,
    AwaitEof,
}

pub struct RunSpec<'a> {
    pub child: ChildSpec<'a>,
    pub stdin: Option<Vec<u8>>,
    pub stdout: Capture,
    pub stderr: Capture,
    #[expect(
        dead_code,
        reason = "the prior launch always read both pipes to their end"
    )]
    pub leader_exit: LeaderExit,
}

#[derive(Clone, Default)]
pub struct CancelSignal(Arc<AtomicBool>);

impl CancelSignal {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Default)]
pub struct Captured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_total: u64,
    pub stderr_total: u64,
    pub io: Option<ChildError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    Confirmed,
    LeaderOnly,
    #[expect(
        dead_code,
        reason = "the prior launch waited on the leader without a budget"
    )]
    Unconfirmed,
}

#[derive(Debug)]
pub enum RunOutcome {
    Exited {
        code: i32,
        capture: Captured,
        cleanup: Cleanup,
    },
    #[expect(
        dead_code,
        reason = "the prior launch reported a signal death as exit -1"
    )]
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
    SpawnFailed(ChildError),
}

#[expect(
    dead_code,
    reason = "the prior launch knew one failure class; the rest are the pinned names"
)]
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

impl std::fmt::Display for ChildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

/// The prior launch had no capture modes: every byte read is kept.
fn keep(_capture: &Capture, bytes: Vec<u8>) -> Vec<u8> {
    bytes
}

pub async fn run(spec: RunSpec<'_>, deadline: Instant, cancel: CancelSignal) -> RunOutcome {
    let env = compose_env(&spec.child.base, &spec.child.policy);
    let mut command = tokio::process::Command::new(&spec.child.program);
    command
        .args(&spec.child.args)
        .current_dir(&spec.child.cwd)
        .env_clear()
        .envs(&env)
        .stdin(if spec.stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return RunOutcome::SpawnFailed(ChildError::LaunchFailed);
    };
    if let (Some(bytes), Some(mut stdin)) = (spec.stdin, child.stdin.take()) {
        let _ = stdin.write_all(&bytes).await;
    }
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let drain = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        (out, err)
    };
    let stopped = async {
        loop {
            if cancel.is_cancelled() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::pin!(drain);
    tokio::select! {
        (out, err) = &mut drain => {
            let status = child.wait().await;
            let capture = Captured {
                stdout_total: out.len() as u64,
                stderr_total: err.len() as u64,
                stdout: keep(&spec.stdout, out),
                stderr: keep(&spec.stderr, err),
                io: None,
            };
            match status.ok().and_then(|status| status.code()) {
                Some(code) => RunOutcome::Exited { code, capture, cleanup: Cleanup::Confirmed },
                None => RunOutcome::Exited { code: -1, capture, cleanup: Cleanup::Confirmed },
            }
        }
        cancelled = stopped => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let capture = Captured::default();
            if cancelled {
                RunOutcome::Cancelled { capture, cleanup: Cleanup::Confirmed }
            } else {
                RunOutcome::TimedOut { capture, cleanup: Cleanup::Confirmed }
            }
        }
    }
}

/// Drives `run` on the caller's runtime when there is one, else on a new one.
pub fn run_blocking(spec: RunSpec<'_>, deadline: Instant) -> RunOutcome {
    let future = run(spec, deadline, CancelSignal::new());
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(future),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future),
    }
}
