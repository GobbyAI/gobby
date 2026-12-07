//! Worker bodies for `run` (pipes) and `stream_bytes` (spooled files).
//!
//! Ports `_run_git_worker` and `_stream_git_worker` from
//! `src/gobby/utils/daemon_git.py:621-730`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread;

use super::control::Control;
use super::spawn::{SpawnPlan, exit_code, kill_group, spawn_child};
use super::{MAX_STREAM_STDERR_BYTES, STREAM_CHUNK_BYTES, SpawnFailure};

/// What a worker reports once it no longer owns a child.
pub(super) enum Report<T> {
    Exited {
        code: i32,
        output: T,
        stderr: Vec<u8>,
    },
    SpawnFailed(SpawnFailure),
}

fn os_failure(error: &std::io::Error) -> SpawnFailure {
    SpawnFailure::Os(error.to_string())
}

/// Kill and reap a child whose worker hit an I/O error after spawn.
fn abandon(child: &mut Child, error: &std::io::Error) -> SpawnFailure {
    kill_group(child);
    let _ = child.wait();
    os_failure(error)
}

/// Spawn with pipes, feed stdin, read both streams to the end and reap the leader.
pub(super) fn run_worker(
    plan: &SpawnPlan,
    stdin: Option<Vec<u8>>,
    control: &Arc<Control>,
) -> Report<Vec<u8>> {
    control.begin_spawn();
    let stdin_mode = if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = match spawn_child(plan, stdin_mode, Stdio::piped(), Stdio::piped()) {
        Ok(child) => child,
        Err(failure) => {
            control.mark_finished();
            return Report::SpawnFailed(failure);
        }
    };
    control.attach(child.id());
    let writer = child.stdin.take().zip(stdin).map(|(mut pipe, bytes)| {
        thread::spawn(move || {
            // A child that exits without reading closes the pipe; Python ignores that too.
            let _ = pipe.write_all(&bytes);
        })
    });
    let readers = [
        child.stdout.take().map(read_all),
        child.stderr.take().map(read_all),
    ];
    let status = control.supervise(&mut child, || {
        readers
            .iter()
            .flatten()
            .all(thread::JoinHandle::is_finished)
            && writer.as_ref().is_none_or(thread::JoinHandle::is_finished)
    });
    let [stdout, stderr] = readers.map(|reader| {
        reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    });
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    control.mark_finished();
    match status {
        Ok(status) => Report::Exited {
            code: exit_code(status),
            output: stdout,
            stderr,
        },
        Err(error) => Report::SpawnFailed(abandon(&mut child, &error)),
    }
}

fn read_all(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Spawn with spooled stdout and stderr, reap the leader, and keep the capped stderr.
/// The spooled stdout is handed back for consumption.
pub(super) fn stream_worker(plan: &SpawnPlan, control: &Arc<Control>) -> Report<File> {
    control.begin_spawn();
    let spooled =
        tempfile::tempfile().and_then(|out| Ok((out.try_clone()?, out, tempfile::tempfile()?)));
    let (stdout_handle, stdout, stderr_file) = match spooled {
        Ok(files) => files,
        Err(error) => {
            control.mark_finished();
            return Report::SpawnFailed(os_failure(&error));
        }
    };
    let stderr_handle = match stderr_file.try_clone() {
        Ok(handle) => handle,
        Err(error) => {
            control.mark_finished();
            return Report::SpawnFailed(os_failure(&error));
        }
    };
    let mut child = match spawn_child(
        plan,
        Stdio::null(),
        stdout_handle.into(),
        stderr_handle.into(),
    ) {
        Ok(child) => child,
        Err(failure) => {
            control.mark_finished();
            return Report::SpawnFailed(failure);
        }
    };
    control.attach(child.id());
    // Python's stream worker waits on the leader alone; its output goes to files.
    let supervised = control.supervise(&mut child, || true);
    finish_stream(control, &mut child, supervised, stdout, stderr_file)
}

/// Read back the capped stderr spool and rewind stdout once supervision ends, then report.
pub(super) fn finish_stream(
    control: &Control,
    child: &mut Child,
    supervised: std::io::Result<ExitStatus>,
    mut stdout: File,
    mut stderr_file: File,
) -> Report<File> {
    let outcome = supervised.and_then(|status| {
        stderr_file.seek(SeekFrom::Start(0))?;
        let mut stderr = Vec::new();
        (&mut stderr_file)
            .take(MAX_STREAM_STDERR_BYTES as u64)
            .read_to_end(&mut stderr)?;
        stdout.seek(SeekFrom::Start(0))?;
        Ok((status, stderr))
    });
    control.mark_finished();
    match outcome {
        Ok((status, stderr)) => Report::Exited {
            code: exit_code(status),
            output: stdout,
            stderr,
        },
        Err(error) => Report::SpawnFailed(abandon(child, &error)),
    }
}

/// Feed the spooled stdout to `consume` in fixed chunks until EOF, a consumer error or
/// an expired deadline. Returns `Ok(false)` when the deadline stopped delivery.
pub(super) fn consume_spool<E>(
    control: &Control,
    stdout: &mut File,
    mut consume: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<Result<bool, E>, std::io::Error> {
    if !control.begin_consuming() {
        return Ok(Ok(false));
    }
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        control.expire_if_due();
        if control.kill_requested() {
            return Ok(Ok(false));
        }
        let filled = fill(stdout, &mut chunk)?;
        if filled == 0 {
            return Ok(Ok(true));
        }
        if let Err(error) = consume(&chunk[..filled]) {
            return Ok(Err(error));
        }
    }
}

/// Read up to a full chunk, as one buffered `file.read(n)` does at a regular file.
fn fill(file: &mut File, chunk: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < chunk.len() {
        match file.read(&mut chunk[filled..])? {
            0 => break,
            read => filled += read,
        }
    }
    Ok(filled)
}
