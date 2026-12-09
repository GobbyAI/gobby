use super::{GitChildError, GitExit, GitOutput};
use std::io::{self, Read, Write};
use std::process::{Child, Command};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(super) fn run(
    command: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
) -> Result<GitOutput, GitChildError> {
    let mut child = command.spawn().map_err(|_| GitChildError::SpawnFailed)?;
    let result = communicate(&mut child, stdin, timeout, on_spawn);
    if result.is_err() {
        // This interim engine owns only the direct child. Its I/O workers can finish
        // independently if a descendant still holds one of the other pipe ends.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn communicate(
    child: &mut Child,
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
) -> Result<GitOutput, GitChildError> {
    let started = Instant::now();
    let stdout = drain(child.stdout.take().ok_or(GitChildError::SpawnFailed)?)?;
    let stderr = drain(child.stderr.take().ok_or(GitChildError::SpawnFailed)?)?;
    let writer = stdin
        .map(|bytes| {
            let mut pipe = child.stdin.take().ok_or(GitChildError::SpawnFailed)?;
            let bytes = bytes.to_vec();
            thread::Builder::new()
                .spawn(move || match pipe.write_all(&bytes) {
                    Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    result => result,
                })
                .map_err(|_| GitChildError::SpawnFailed)
        })
        .transpose()?;
    on_spawn(child.id());

    let mut exit = None;
    loop {
        if exit.is_none() {
            exit = child.try_wait().map_err(|_| GitChildError::SpawnFailed)?;
        }
        if let Some(status) = exit
            && stdout.is_finished()
            && stderr.is_finished()
            && writer.as_ref().is_none_or(JoinHandle::is_finished)
        {
            if let Some(writer) = writer {
                finish(writer)?;
            }
            return Ok(GitOutput {
                status: status.code().map_or(GitExit::Signaled, GitExit::Code),
                stdout: finish(stdout)?,
                stderr: finish(stderr)?,
            });
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(GitChildError::TimedOut);
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

fn drain(
    mut pipe: impl Read + Send + 'static,
) -> Result<JoinHandle<io::Result<Vec<u8>>>, GitChildError> {
    thread::Builder::new()
        .spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map_err(|_| GitChildError::SpawnFailed)
}

fn finish<T>(worker: JoinHandle<io::Result<T>>) -> Result<T, GitChildError> {
    worker
        .join()
        .map_err(|_| GitChildError::SpawnFailed)?
        .map_err(|_| GitChildError::SpawnFailed)
}
