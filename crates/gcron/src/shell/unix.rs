use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, read};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use crate::executor::{ActionResult, ShellResult};
use crate::model::RunStatus;
use crate::output_files::{CapturedOutput, OutputFiles};
use crate::output_json::{ShellJsonResult, shell_json_result};

const SHELL_TIMEOUT_SECONDS: u32 = 60;
const SHELL_ERROR_TAIL_CHARS: usize = 2_000;

struct ShellSpec<'a> {
    command: &'a str,
    args: Vec<&'a str>,
    cwd: Option<&'a str>,
    timeout: ShellTimeout,
}

enum ShellTimeout {
    Timed { seconds: f64, text: String },
    Unlimited,
    InvalidType(&'static str),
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
        let timeout = match config.get("timeout_seconds") {
            None => ShellTimeout::Timed {
                seconds: f64::from(SHELL_TIMEOUT_SECONDS),
                text: SHELL_TIMEOUT_SECONDS.to_string(),
            },
            Some(Value::Null) => ShellTimeout::Unlimited,
            Some(Value::Bool(enabled)) => ShellTimeout::Timed {
                seconds: f64::from(u8::from(*enabled)),
                text: if *enabled { "True" } else { "False" }.into(),
            },
            Some(Value::Number(seconds)) => ShellTimeout::Timed {
                seconds: seconds.as_f64().unwrap_or(f64::INFINITY),
                text: seconds.to_string(),
            },
            Some(Value::String(_)) => ShellTimeout::InvalidType("str"),
            Some(Value::Array(_)) => ShellTimeout::InvalidType("list"),
            Some(Value::Object(_)) => ShellTimeout::InvalidType("dict"),
        };
        Ok(Self {
            command,
            args,
            cwd,
            timeout,
        })
    }
}

pub(super) async fn run(
    config: &Value,
    files: &OutputFiles,
    run_id: Uuid,
    mut stop: watch::Receiver<bool>,
    drain_grace: Duration,
    stop_deadline: watch::Receiver<Option<std::time::Instant>>,
) -> Result<ShellResult, DomainError> {
    if *stop.borrow() {
        return Err(cancelled());
    }
    let spec = ShellSpec::from_config(config)?;
    let (mut process, reader) = ProcessTree::launch(&spec).map_err(internal)?;
    let (deadline, immediate_end) = match &spec.timeout {
        ShellTimeout::Timed { seconds, .. } if *seconds <= 0.0 => (None, Some(End::TimedOut)),
        ShellTimeout::Timed { seconds, .. } => (
            Duration::try_from_secs_f64(*seconds)
                .ok()
                .and_then(|delay| Instant::now().checked_add(delay)),
            None,
        ),
        ShellTimeout::Unlimited => (None, None),
        ShellTimeout::InvalidType(kind) => (None, Some(End::InvalidTimeout(kind))),
    };
    let (interrupt_reader, reader_stop) = watch::channel(None);
    let capture_files = files.clone();
    let input = PipeInput {
        reader,
        runtime: Handle::current(),
        stop: reader_stop,
        stop_deadline,
        drain: PipeDrain::Reading,
    };
    let mut captured = tokio::task::spawn_blocking(move || capture_files.capture(run_id, input));
    let mut capture = None;
    let end = if let Some(end) = immediate_end {
        end
    } else {
        tokio::select! {
            biased;
            () = stop_requested(&mut stop) => End::Cancelled,
            () = wait_for_deadline(deadline) => End::TimedOut,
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
                        () = wait_for_deadline(deadline) => End::TimedOut,
                        status = process.wait() => End::Exit(status),
                    }
                }
            }
        }
    };

    let termination = if matches!(&end, End::Exit(Ok(_))) {
        Ok(())
    } else {
        process.terminate(matches!(end, End::TimedOut)).await
    };
    let capture = match capture {
        Some(result) => result,
        None => {
            // Start the grace here so queued capture work uses the same deadline.
            interrupt_reader.send_replace(Some(Instant::now() + drain_grace));
            captured
                .await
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
    InvalidTimeout(&'static str),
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
    let keep_output = !matches!(end, End::TimedOut | End::InvalidTimeout(_));
    let error = match end {
        End::Exit(Ok(status)) => command_error(status, &output, capture.decoded_chars),
        End::Exit(Err(error)) => return Err(internal(error)),
        End::TimedOut => {
            let ShellTimeout::Timed { text, .. } = &spec.timeout else {
                return Err(internal("shell timed out without a deadline"));
            };
            let reason = format!("Shell command timed out after {text}s");
            match &capture.input_error {
                Some(error) => format!("{reason}. Cron output capture failed: {error}"),
                None => reason,
            }
        }
        End::InvalidTimeout(kind) => {
            format!("'<=' not supported between instances of '{kind}' and 'int'")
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
        output: keep_output.then_some(output),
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

async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

struct PipeInput {
    reader: Receiver,
    runtime: Handle,
    stop: watch::Receiver<Option<Instant>>,
    stop_deadline: watch::Receiver<Option<std::time::Instant>>,
    drain: PipeDrain,
}

enum PipeDrain {
    Reading,
    Buffered { remaining: usize, deadline: Instant },
    Incomplete,
}

impl Read for PipeInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let fd = self.reader.as_raw_fd();
        if matches!(self.drain, PipeDrain::Reading) {
            let received = self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    result = self.stop.wait_for(Option::is_some) => {
                        Err(result.ok().and_then(|deadline| *deadline).unwrap_or_else(Instant::now))
                    }
                    result = self.reader.read(buffer) => Ok(result),
                }
            });
            let deadline = match received {
                Ok(received) => return received,
                Err(deadline) => deadline,
            };
            let available = rustix::io::ioctl_fionread(&self.reader)?;
            self.drain = PipeDrain::Buffered {
                remaining: usize::try_from(available).map_err(io::Error::other)?,
                deadline,
            };
        }
        let PipeDrain::Buffered {
            remaining,
            deadline,
        } = &mut self.drain
        else {
            return Err(pipe_still_open());
        };
        if *remaining != 0 {
            let length = (*remaining).min(buffer.len());
            let count = read(fd, &mut buffer[..length]).map_err(io::Error::from)?;
            *remaining -= count;
            return Ok(count);
        }
        // Keep one byte raced in after the snapshot, then stop.
        let count = self.runtime.block_on(read_stopped_pipe_tail(
            &mut self.reader,
            &mut buffer[..1],
            *deadline,
            &mut self.stop_deadline,
        ))?;
        if count != 0 {
            self.drain = PipeDrain::Incomplete;
        }
        Ok(count)
    }
}

async fn read_stopped_pipe_tail(
    reader: &mut Receiver,
    byte: &mut [u8],
    deadline: Instant,
    stop_deadline: &mut watch::Receiver<Option<std::time::Instant>>,
) -> io::Result<usize> {
    match read(reader.as_raw_fd(), byte) {
        Ok(count) => return Ok(count),
        Err(Errno::EAGAIN) => {}
        Err(error) => return Err(error.into()),
    }
    let now = Instant::now();
    if now >= deadline
        || stop_deadline
            .borrow()
            .is_some_and(|stop| now >= Instant::from_std(stop))
    {
        return Err(pipe_still_open());
    }
    tokio::select! {
        biased;
        () = sleep_until(deadline) => Err(pipe_still_open()),
        () = wait_for_stop_bound(stop_deadline) => Err(pipe_still_open()),
        result = reader.read(byte) => result,
    }
}

async fn wait_for_stop_bound(stop_deadline: &mut watch::Receiver<Option<std::time::Instant>>) {
    loop {
        let deadline = stop_deadline.borrow_and_update().map(Instant::from_std);
        tokio::select! {
            biased;
            () = wait_for_deadline(deadline) => return,
            result = stop_deadline.changed() => {
                if result.is_err() {
                    return wait_for_deadline(deadline).await;
                }
            }
        }
    }
}

fn pipe_still_open() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "cron pipe outlived process teardown",
    )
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
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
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

    async fn terminate(&mut self, timed_out: bool) -> io::Result<()> {
        if self.child.id().is_none() {
            return Ok(());
        }
        if timed_out && let Err(error) = self.signal(Signal::SIGTERM) {
            tracing::warn!(%error, "could not send TERM to the timed-out cron process group");
        }
        // Keep the leader unreaped through forced termination so the group ID cannot be reused.
        let forced = self.signal(Signal::SIGKILL);
        let darwin_group_denied = cfg!(target_os = "macos")
            && forced
                .as_ref()
                .is_err_and(|error| error.raw_os_error() == Some(Errno::EPERM as i32));
        // Darwin reports EPERM for groups with only exited members.
        if darwin_group_denied && self.child.try_wait()?.is_some() {
            return Ok(());
        }
        if forced.is_err() {
            // A group signal failure still requires an attempt to stop and reap the leader.
            if let Err(error) = self.child.start_kill() {
                tracing::warn!(%error, "could not force-kill the cron process leader");
            }
        }
        let status = self.wait().await?;
        // An exiting leader may be absent from the group iteration before wait can reap it.
        // If the fallback killed a live leader, retain the original group signal error.
        if darwin_group_denied && status.signal() != Some(Signal::SIGKILL as i32) {
            return Ok(());
        }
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
    use std::io::Write;

    #[test]
    fn shell_uses_sixty_seconds_without_a_configured_timeout() -> Result<(), DomainError> {
        let config = json!({"command": "fixture"});
        let spec = ShellSpec::from_config(&config)?;
        assert!(
            matches!(spec.timeout, ShellTimeout::Timed { seconds: 60.0, text } if text == "60")
        );
        let unlimited = json!({"command": "fixture", "timeout_seconds": null});
        assert!(matches!(
            ShellSpec::from_config(&unlimited)?.timeout,
            ShellTimeout::Unlimited
        ));
        Ok(())
    }

    #[tokio::test]
    async fn stopped_pipe_drains_buffered_bytes_with_a_writer_still_open() -> io::Result<()> {
        let (reader, mut writer) = io::pipe()?;
        let expected = b"provable buffered output";
        writer.write_all(expected)?;
        let reader = Receiver::from_owned_fd(reader.into())?;
        let (_stop, stop) = watch::channel(Some(Instant::now()));
        let runtime = Handle::current();
        let (buffered, result) = tokio::task::spawn_blocking(move || {
            let mut input = PipeInput {
                reader,
                runtime,
                stop,
                stop_deadline: watch::channel(None).1,
                drain: PipeDrain::Reading,
            };
            let mut buffered = Vec::new();
            let result = input.read_to_end(&mut buffered);
            (buffered, result)
        })
        .await
        .map_err(io::Error::other)?;
        assert_eq!(buffered, expected);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(writer);
        Ok(())
    }

    #[tokio::test]
    async fn stopped_empty_pipe_accepts_eof_after_the_first_read_would_block() -> io::Result<()> {
        let (reader, writer) = io::pipe()?;
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut byte = [0];
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stop_deadline = watch::channel(None).1;
        let read = read_stopped_pipe_tail(&mut reader, &mut byte, deadline, &mut stop_deadline);
        tokio::pin!(read);

        let first_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
        assert!(
            first_poll.is_pending(),
            "the empty pipe still has a writer: {first_poll:?}"
        );
        drop(writer);
        assert_eq!(
            read.await?,
            0,
            "the same pipe reaches EOF before the deadline"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_empty_pipe_with_an_open_writer_at_deadline_is_incomplete() -> io::Result<()> {
        let (reader, _writer) = io::pipe()?;
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut byte = [0];
        let budget = Duration::from_millis(50);
        let mut stop_deadline = watch::channel(None).1;
        let read = read_stopped_pipe_tail(
            &mut reader,
            &mut byte,
            Instant::now() + budget,
            &mut stop_deadline,
        );
        tokio::pin!(read);
        let first_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
        assert!(
            first_poll.is_pending(),
            "the deadline is still in the future: {first_poll:?}"
        );
        tokio::time::advance(budget).await;
        let error = read.await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(error.to_string(), "cron pipe outlived process teardown");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn lease_loss_shortens_an_open_pipe_wait_to_the_stop_bound() -> io::Result<()> {
        let (reader, _writer) = io::pipe()?;
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut byte = [0];
        let (limit, mut stop_deadline) = watch::channel(None);
        let started = Instant::now();
        let read = read_stopped_pipe_tail(
            &mut reader,
            &mut byte,
            started + Duration::from_millis(250),
            &mut stop_deadline,
        );
        tokio::pin!(read);
        let first_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending());

        let bound = started + Duration::from_millis(10);
        tokio::time::advance(Duration::from_millis(10)).await;
        let without_stop_bound =
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
        assert!(
            without_stop_bound.is_pending(),
            "the grace alone still permits a wait"
        );
        limit.send_replace(Some(bound.into_std()));
        let error = tokio::time::timeout_at(bound + Duration::from_millis(2), read)
            .await
            .expect("pipe wait ends within the stop deadline")
            .unwrap_err();
        assert_eq!(error.to_string(), "cron pipe outlived process teardown");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn zero_pipe_grace_probes_without_waiting() -> io::Result<()> {
        let (reader, writer) = io::pipe()?;
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut byte = [0];
        let mut stop_deadline = watch::channel(None).1;
        let now = Instant::now();
        let error = read_stopped_pipe_tail(&mut reader, &mut byte, now, &mut stop_deadline)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(Instant::now(), now);
        drop(writer);
        assert_eq!(
            read_stopped_pipe_tail(&mut reader, &mut byte, now, &mut stop_deadline).await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn stopped_pipe_keeps_only_one_byte_written_after_the_snapshot() -> io::Result<()> {
        let (reader, mut writer) = io::pipe()?;
        let reader = Receiver::from_owned_fd(reader.into())?;
        let (_stop, stop) = watch::channel(Some(Instant::now()));
        let runtime = Handle::current();
        let (buffered, count, result) = tokio::task::spawn_blocking(move || {
            let mut input = PipeInput {
                reader,
                runtime,
                stop,
                stop_deadline: watch::channel(None).1,
                drain: PipeDrain::Buffered {
                    remaining: 0,
                    deadline: Instant::now() + Duration::from_millis(50),
                },
            };
            writer.write_all(b"late bytes")?;
            let mut buffered = [0; 16];
            let count = input.read(&mut buffered)?;
            writer.write_all(b"still writing")?;
            let result = input.read(&mut buffered[count..]);
            Ok::<_, io::Error>((buffered, count, result))
        })
        .await
        .map_err(io::Error::other)??;
        assert_eq!(&buffered[..count], b"l");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        Ok(())
    }
}
