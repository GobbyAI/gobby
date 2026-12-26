//! The only way from this crate to a docker process.
//!
//! The compose file pins container and volume names, and the project name comes from the
//! directory's name, so docker started from a temporary home still manages the production
//! containers. Under test protection a run is therefore refused before a process starts.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::child::{
    CancelSignal, Capture, ChildError, ChildSpec, EnvPolicy, LeaderExit, LookupMode,
    ProviderEnvironment, RunOutcome, RunSpec, StopLadder, resolve_executable, run,
};

/// How long a stopped tree gets to end by itself, and then to be reaped.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// What is kept of each output stream.
const MAX_OUTPUT: usize = 64 * 1024;

/// The docker executable of one environment.
pub struct Docker {
    program: OsString,
}

/// One docker command.
pub struct Invocation<'a> {
    /// Names the call in the refusal under test protection.
    pub context: &'a str,
    pub args: Vec<OsString>,
    pub directory: &'a Path,
    pub environment: &'a ProviderEnvironment,
    /// Added to `environment`. Passwords travel here and nowhere else.
    pub overlay: ProviderEnvironment,
    pub limit: Duration,
    pub cancel: &'a CancelSignal,
}

/// The end of a docker command that ran to its end. A signal is a negative code.
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    /// The start of `stdout` was dropped, so it is no complete answer.
    pub stdout_cut: bool,
    pub stderr: Vec<u8>,
}

pub enum DockerError {
    /// Test protection refused the run. No process started.
    Protected(String),
    TimedOut,
    Interrupted,
    /// Docker could not be run. The class carries no path, argument or value.
    Failed(ChildError),
}

impl Docker {
    /// Looks docker up in the absolute entries of the environment's `PATH`.
    pub fn find(environment: &ProviderEnvironment) -> Option<Self> {
        resolve_executable(
            OsStr::new("docker"),
            Path::new("."),
            value(environment, "PATH"),
            LookupMode::AbsolutePathOnly,
        )
        .map(|program| Self { program })
    }

    /// Runs one command in its own process group. At the limit, or when it is interrupted, the
    /// whole group ends: a compose plugin that outlives its docker command keeps changing the
    /// project.
    pub async fn run(&self, call: Invocation<'_>) -> Result<Output, DockerError> {
        ensure_allowed(call.environment, call.context).map_err(DockerError::Protected)?;
        let child = ChildSpec::new(self.program.clone(), call.directory)
            .args(call.args)
            .env(
                call.environment.clone(),
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay: call.overlay,
                },
            )
            .stop(StopLadder::graceful(STOP_GRACE, STOP_GRACE));
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: Capture::Tail(MAX_OUTPUT),
            stderr: Capture::Tail(MAX_OUTPUT),
            leader_exit: LeaderExit::AwaitEof,
        };
        let (code, capture) =
            match run(spec, Instant::now() + call.limit, call.cancel.clone()).await {
                RunOutcome::Exited { code, capture, .. } => (code, capture),
                RunOutcome::Signaled {
                    signal, capture, ..
                } => (-signal, capture),
                RunOutcome::TimedOut { .. } => return Err(DockerError::TimedOut),
                RunOutcome::Cancelled { .. } => return Err(DockerError::Interrupted),
                RunOutcome::StageUnmet { .. } => {
                    return Err(DockerError::Failed(ChildError::LaunchFailed));
                }
                RunOutcome::SpawnFailed(error) => return Err(DockerError::Failed(error)),
            };
        if let Some(error) = capture.io {
            return Err(DockerError::Failed(error));
        }
        Ok(Output {
            code,
            stdout_cut: capture.stdout_total > capture.stdout.len() as u64,
            stdout: whole_lines(capture.stdout, capture.stdout_total),
            stderr: whole_lines(capture.stderr, capture.stderr_total),
        })
    }
}

/// Drops the first line of a stream that was cut to its end: a password that lost its front is
/// no longer found by the mask.
fn whole_lines(mut kept: Vec<u8>, total: u64) -> Vec<u8> {
    if total > kept.len() as u64 {
        let cut = kept.iter().position(|byte| *byte == b'\n');
        kept.drain(..cut.map_or(kept.len(), |cut| cut + 1));
    }
    kept
}

fn ensure_allowed(environment: &ProviderEnvironment, context: &str) -> Result<(), String> {
    let text =
        |name| value(environment, name).map(|value| value.to_string_lossy().to_ascii_lowercase());
    // Any other value protects, so that an unknown one fails closed.
    let protected = text("GOBBY_TEST_PROTECT")
        .is_some_and(|value| !["", "0", "false", "no", "off"].contains(&value.trim()));
    // Only these exact values opt in; one with a space around it does not.
    let opted_in = text("GOBBY_TEST_ALLOW_DOCKER")
        .is_some_and(|value| ["1", "true", "yes"].contains(&value.as_str()));
    if !protected || opted_in {
        return Ok(());
    }
    Err(format!(
        "GOBBY_TEST_PROTECT blocks real Docker execution ({context}). \
         Set GOBBY_TEST_ALLOW_DOCKER=1 only in a fully isolated environment."
    ))
}

fn value<'a>(environment: &'a ProviderEnvironment, name: &str) -> Option<&'a OsStr> {
    environment
        .iter()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key.as_os_str() == name
            }
        })
        .map(|(_, value)| value.as_os_str())
}
