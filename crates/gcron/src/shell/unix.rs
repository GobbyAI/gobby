use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use uuid::Uuid;

use crate::executor::{ActionResult, ShellResult, action_timeout};
use crate::model::RunStatus;
use crate::output_files::{CapturedOutput, OutputFiles};
use crate::output_json::{ShellJsonResult, shell_json_result};

const SHELL_TIMEOUT: Duration = Duration::from_secs(60);
// Existing native process-group exit grace and lease-loss drain bound.
const GROUP_EXIT_WAIT: Duration = Duration::from_millis(1500);
const PIPE_DRAIN_BOUND: Duration = Duration::from_secs(5);
const SHELL_ERROR_TAIL_CHARS: usize = 2_000;

struct ShellSpec<'a> {
    command: &'a str,
    args: Vec<&'a str>,
    cwd: Option<&'a str>,
    deadline: Duration,
    timeout_text: String,
}

impl<'a> ShellSpec<'a> {
    fn from_config(config: &'a Value) -> Result<Self, DomainError> {
        let command = config
            .get("command")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| validation("shell action requires 'command' in action_config"))?;
        let args = match config.get("args") {
            None => Vec::new(),
            Some(Value::Array(args)) => args
                .iter()
                .map(|arg| {
                    arg.as_str()
                        .ok_or_else(|| validation("shell action args must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(validation("shell action args must be an array")),
        };
        let cwd = match config.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(cwd)) => Some(cwd.as_str()),
            Some(_) => return Err(validation("shell action cwd must be a path")),
        };
        let seconds = config.get("timeout_seconds");
        let deadline = action_timeout(seconds, SHELL_TIMEOUT)?;
        let timeout_text = seconds
            .filter(|value| !value.is_null())
            .map_or_else(|| "60".into(), Value::to_string);
        Ok(Self {
            command,
            args,
            cwd,
            deadline,
            timeout_text,
        })
    }
}

pub(super) async fn run(
    config: &Value,
    files: &OutputFiles,
    run_id: Uuid,
    mut stop: watch::Receiver<bool>,
) -> Result<ShellResult, DomainError> {
    if *stop.borrow() {
        return Err(cancelled());
    }
    let spec = ShellSpec::from_config(config)?;
    let deadline = Instant::now()
        .checked_add(spec.deadline)
        .ok_or_else(|| validation("shell timeout exceeds the runtime clock range"))?;
    let (mut process, reader) = ProcessTree::launch(&spec).map_err(internal)?;
    let (interrupt_reader, reader_stop) = watch::channel(false);
    let capture_files = files.clone();
    let input = PipeInput {
        reader,
        runtime: Handle::current(),
        stop: reader_stop,
    };
    let mut captured = tokio::task::spawn_blocking(move || capture_files.capture(run_id, input));
    let mut capture = None;
    let end = tokio::select! {
        biased;
        () = stop_requested(&mut stop) => End::Cancelled,
        () = sleep_until(deadline) => End::TimedOut,
        result = &mut captured => {
            let result = result.map_err(internal).and_then(|capture| capture.map_err(internal));
            let read_failed = result.as_ref().is_ok_and(|output| output.facts.input_error.is_some());
            let published = result.is_ok();
            capture = Some(result);
            if read_failed || !published {
                End::CaptureFailed
            } else {
                tokio::select! {
                    biased;
                    () = stop_requested(&mut stop) => End::Cancelled,
                    () = sleep_until(deadline) => End::TimedOut,
                    status = process.wait() => End::Exit(status),
                }
            }
        }
    };

    let termination = if matches!(&end, End::Exit(Ok(_))) {
        Ok(())
    } else {
        process.terminate().await
    };
    let capture = match capture {
        Some(result) => result,
        None => {
            let joined = match timeout(PIPE_DRAIN_BOUND, &mut captured).await {
                Ok(joined) => joined,
                Err(_) => {
                    interrupt_reader.send_replace(true);
                    captured.await
                }
            };
            joined
                .map_err(internal)
                .and_then(|result| result.map_err(internal))
        }
    };
    termination.map_err(internal)?;
    if matches!(end, End::Cancelled) || *stop.borrow() {
        return Err(cancelled());
    }
    let capture = capture?;
    if matches!(&end, End::Exit(Ok(status)) if status.success()) {
        let files = files.clone();
        let result = tokio::task::spawn_blocking(move || successful_exit(&files, capture))
            .await
            .map_err(internal)??;
        if *stop.borrow() {
            return Err(cancelled());
        }
        return Ok(result);
    }
    terminal_result(end, &spec, capture)
}

fn successful_exit(
    files: &OutputFiles,
    captured: CapturedOutput,
) -> Result<ShellResult, DomainError> {
    let CapturedOutput {
        facts: capture,
        output,
    } = captured;
    let raw = files.open_capture(&capture).map_err(internal)?;
    let (status, output, error) = match shell_json_result(raw.get(), &output).map_err(internal)? {
        ShellJsonResult::Text => (RunStatus::Completed, Some(output), None),
        ShellJsonResult::ReportedFailure(error) => (RunStatus::Failed, Some(output), Some(error)),
        ShellJsonResult::ParseFailure(error) => (RunStatus::Failed, None, Some(error)),
    };
    let action = ActionResult {
        status,
        output,
        error,
    };
    Ok(ShellResult { action, capture })
}

enum End {
    Exit(io::Result<ExitStatus>),
    TimedOut,
    Cancelled,
    CaptureFailed,
}

fn terminal_result(
    end: End,
    spec: &ShellSpec<'_>,
    captured: CapturedOutput,
) -> Result<ShellResult, DomainError> {
    let CapturedOutput {
        facts: capture,
        output,
    } = captured;
    let error = match end {
        End::Exit(Ok(status)) => command_error(status, &output, capture.decoded_chars),
        End::Exit(Err(error)) => return Err(internal(error)),
        End::TimedOut => {
            let reason = format!("Shell command timed out after {}s", spec.timeout_text);
            match &capture.input_error {
                Some(error) => format!("{reason}. Cron output capture failed: {error}"),
                None => reason,
            }
        }
        End::Cancelled => return Err(cancelled()),
        End::CaptureFailed => format!(
            "Cron output capture failed: {}",
            capture
                .input_error
                .as_ref()
                .map_or_else(|| "unknown error".into(), ToString::to_string)
        ),
    };
    let action = ActionResult {
        status: RunStatus::Failed,
        output: Some(output),
        error: Some(error),
    };
    Ok(ShellResult { action, capture })
}

fn command_error(status: ExitStatus, output: &str, decoded_chars: u64) -> String {
    let code = status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or_default());
    if decoded_chars <= SHELL_ERROR_TAIL_CHARS as u64 {
        format!("Command exited with code {code}: {output}")
    } else {
        let start = output
            .char_indices()
            .rev()
            .nth(SHELL_ERROR_TAIL_CHARS - 1)
            .map_or(0, |(index, _)| index);
        format!(
            "Command exited with code {code}: [truncated]\n{} full output stored on cron run ({} chars)",
            &output[start..],
            decoded_chars
        )
    }
}

fn validation(message: &str) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

fn internal(error: impl std::fmt::Display) -> DomainError {
    DomainError::new(
        DomainErrorClass::Internal,
        format!("cron shell action failed: {error}"),
    )
}

fn cancelled() -> DomainError {
    DomainError::new(DomainErrorClass::Unavailable, "cron_shell_cancelled")
}

async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

struct PipeInput {
    reader: Receiver,
    runtime: Handle,
    stop: watch::Receiver<bool>,
}

impl Read for PipeInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.stop.wait_for(|stopping| *stopping) => Err(io::Error::new(io::ErrorKind::TimedOut, "cron pipe outlived process teardown")),
                result = self.reader.read(buffer) => result,
            }
        })
    }
}

struct ProcessTree {
    child: Child,
    group: i32,
}

impl ProcessTree {
    fn launch(spec: &ShellSpec<'_>) -> io::Result<(Self, Receiver)> {
        let (reader, writer) = io::pipe()?;
        let reader = Receiver::from_owned_fd(reader.into())?;
        let mut command = Command::new(spec.command);
        command
            .args(&spec.args)
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .process_group(0)
            .kill_on_drop(true);
        if let Some(cwd) = spec.cwd {
            command.current_dir(cwd);
        }
        let child = command.spawn()?;
        let group = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| io::Error::other("invalid cron process group"))?;
        Ok((Self { child, group }, reader))
    }

    async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    async fn terminate(&mut self) -> io::Result<()> {
        if self.child.id().is_none() {
            return Ok(());
        }
        let term = self.signal(Signal::SIGTERM);
        if matches!(term, Ok(true)) {
            // Keep the leader unreaped through TERM/force-kill so the group ID cannot be reused.
            sleep(GROUP_EXIT_WAIT).await;
        }
        let forced = self.signal(Signal::SIGKILL);
        if forced.is_err() {
            // A group signal failure still requires an attempt to stop and reap the leader.
            if let Err(error) = self.child.start_kill() {
                tracing::warn!(%error, "could not force-kill the cron process leader");
            }
        }
        self.wait().await?;
        forced?;
        Ok(())
    }

    fn signal(&self, signal: Signal) -> io::Result<bool> {
        match killpg(Pid::from_raw(self.group), signal) {
            Ok(()) => Ok(true),
            Err(Errno::ESRCH) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if self.child.id().is_some()
            && let Err(error) = self.signal(Signal::SIGKILL)
        {
            tracing::warn!(group = self.group, %error, "cron process group could not be killed on drop");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shell_uses_sixty_seconds_without_a_configured_timeout() -> Result<(), DomainError> {
        let config = json!({"command": "fixture"});
        let spec = ShellSpec::from_config(&config)?;
        assert_eq!(spec.deadline, Duration::from_secs(60));
        assert_eq!(spec.timeout_text, "60");
        Ok(())
    }
}
