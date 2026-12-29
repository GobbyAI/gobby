//! The only way from this crate to a docker process.
//!
//! The compose file pins container and volume names, and the project name comes from the
//! directory's name, so docker started from a temporary home still manages the production
//! containers. Under test protection a run is therefore refused before a process starts.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use gobby_core::child::{
    CancelSignal, Capture, ChildError, ChildSpec, EnvPolicy, LeaderExit, LookupMode, OwnedChild,
    OwnerLoss, ProviderEnvironment, RunOutcome, RunSpec, StdioSpec, StopLadder, resolve_executable,
    run,
};
use tokio::io::AsyncReadExt as _;
use tokio::process::ChildStderr;

/// How long a stopped tree gets to end by itself, and then to be reaped.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How often a streamed command is asked for its end.
const POLL: Duration = Duration::from_millis(20);
/// What is kept of each output stream.
const MAX_OUTPUT: usize = 64 * 1024;

/// The docker executable of one environment.
#[derive(Clone)]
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

/// The end of a docker command whose data went through files. A signal is a negative code.
pub struct Streamed {
    pub code: i32,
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
        let (limit, cancel) = (call.limit, call.cancel.clone());
        let spec = RunSpec {
            child: self.child(call)?,
            stdin: None,
            stdout: Capture::Tail(MAX_OUTPUT),
            stderr: Capture::Tail(MAX_OUTPUT),
            leader_exit: LeaderExit::AwaitEof,
        };
        let (code, capture) = match run(spec, Instant::now() + limit, cancel).await {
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

    /// Runs one command whose data goes from `stdin` or to `stdout`, which are files of any
    /// size. The limit and an interrupt end the whole group, as in [`Self::run`].
    pub async fn stream(
        &self,
        call: Invocation<'_>,
        stdin: Option<File>,
        stdout: Option<File>,
    ) -> Result<Streamed, DockerError> {
        let (deadline, cancel) = (Instant::now() + call.limit, call.cancel);
        let wired = |file: Option<File>| file.map_or(StdioSpec::Null, StdioSpec::File);
        let spec = self
            .child(call)?
            .stdin(wired(stdin))
            .stdout(wired(stdout))
            .stderr(StdioSpec::Piped);
        let mut child = OwnedChild::spawn(spec, OwnerLoss::Survive)
            .await
            .map_err(DockerError::Failed)?;
        let stderr = child
            .take_stderr()
            .ok_or(DockerError::Failed(ChildError::IoFailed))?;
        let mut reader = tokio::spawn(tail(stderr));
        let status = loop {
            if let Some(status) = child.try_wait().map_err(DockerError::Failed)? {
                break status;
            }
            let stopped = if cancel.is_cancelled() {
                Some(DockerError::Interrupted)
            } else if Instant::now() >= deadline {
                Some(DockerError::TimedOut)
            } else {
                None
            };
            if let Some(stopped) = stopped {
                // An error here says that the tree may still run.
                child
                    .stop(StopLadder::graceful(STOP_GRACE, STOP_GRACE))
                    .await
                    .map_err(DockerError::Failed)?;
                return Err(stopped);
            }
            tokio::time::sleep(POLL).await;
        };
        // The tree is gone, so the pipe ends now unless a stranger holds it.
        let stderr = match tokio::time::timeout(STOP_GRACE, &mut reader).await {
            Ok(Ok(stderr)) => stderr,
            _ => {
                reader.abort();
                Vec::new()
            }
        };
        Ok(Streamed {
            code: exit_code(status),
            stderr,
        })
    }

    fn child(&self, call: Invocation<'_>) -> Result<ChildSpec<'static>, DockerError> {
        ensure_allowed(call.environment, call.context).map_err(DockerError::Protected)?;
        Ok(ChildSpec::new(self.program.clone(), call.directory)
            .args(call.args)
            .env(
                call.environment.clone(),
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay: call.overlay,
                },
            )
            .stop(StopLadder::graceful(STOP_GRACE, STOP_GRACE)))
    }
}

/// The end of `stream`, as [`whole_lines`] leaves it.
async fn tail(mut stream: ChildStderr) -> Vec<u8> {
    let (mut kept, mut total, mut buffer) = (Vec::new(), 0, [0; 8192]);
    while let Ok(count @ 1..) = stream.read(&mut buffer).await {
        kept.extend_from_slice(&buffer[..count]);
        total += count as u64;
        kept.drain(..kept.len().saturating_sub(MAX_OUTPUT));
    }
    whole_lines(kept, total)
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or(-1)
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

/// Whether test protection is on. An unknown value protects, so that it fails closed.
pub(crate) fn is_protected(environment: &ProviderEnvironment) -> bool {
    lowercase(environment, "GOBBY_TEST_PROTECT")
        .is_some_and(|value| !["", "0", "false", "no", "off"].contains(&value.trim()))
}

fn lowercase(environment: &ProviderEnvironment, name: &str) -> Option<String> {
    value(environment, name).map(|value| value.to_string_lossy().to_ascii_lowercase())
}

fn ensure_allowed(environment: &ProviderEnvironment, context: &str) -> Result<(), String> {
    // Only these exact values opt in; one with a space around it does not.
    let opted_in = lowercase(environment, "GOBBY_TEST_ALLOW_DOCKER")
        .is_some_and(|value| ["1", "true", "yes"].contains(&value.as_str()));
    if !is_protected(environment) || opted_in {
        return Ok(());
    }
    Err(format!(
        "GOBBY_TEST_PROTECT blocks real Docker execution ({context}). \
         Set GOBBY_TEST_ALLOW_DOCKER=1 only in a fully isolated environment."
    ))
}

pub(crate) fn value<'a>(environment: &'a ProviderEnvironment, name: &str) -> Option<&'a OsStr> {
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
