//! Line transport over the provider's stdio, the stderr ring and the stop ladder.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Largest accepted stdout frame, excluding its newline.
use crate::agy_tools::ACP_FRAME_BYTES as MAX_FRAME;
const STDERR_CHUNK: usize = 4096;
pub(super) const STDERR_RING: usize = 64 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(15);

/// Newline-delimited reader. The partial line lives in the struct, so a timed-out
/// read loses nothing.
pub(crate) struct LineReader {
    inner: BufReader<ChildStdout>,
    partial: Vec<u8>,
    failed: bool,
}

impl LineReader {
    pub(crate) fn new(stdout: ChildStdout) -> Self {
        Self {
            inner: BufReader::new(stdout),
            partial: Vec::new(),
            failed: false,
        }
    }

    fn oversized(&mut self) -> io::Error {
        self.failed = true;
        self.partial = Vec::new();
        io::Error::new(
            io::ErrorKind::InvalidData,
            "ACP stdout frame exceeds 16 MiB",
        )
    }

    /// The next line without its newline; `None` at EOF.
    pub(crate) async fn read_line(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACP stdout frame exceeds 16 MiB",
            ));
        }
        loop {
            let buffer = self.inner.fill_buf().await?;
            if buffer.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.partial)));
            }
            if let Some(newline) = buffer.iter().position(|&byte| byte == b'\n') {
                self.partial.extend_from_slice(&buffer[..newline]);
                self.inner.consume(newline + 1);
                if self.partial.len() > MAX_FRAME {
                    return Err(self.oversized());
                }
                return Ok(Some(std::mem::take(&mut self.partial)));
            }
            let length = buffer.len();
            self.partial.extend_from_slice(buffer);
            self.inner.consume(length);
            if self.partial.len() > MAX_FRAME {
                return Err(self.oversized());
            }
        }
    }
}

/// Drains provider stderr into a bounded ring for diagnostics.
pub(crate) struct StderrDrain {
    ring: Arc<Mutex<VecDeque<u8>>>,
    finished: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl StderrDrain {
    pub(crate) fn start(stderr: ChildStderr) -> Self {
        Self::from_reader(stderr)
    }

    pub(super) fn from_reader(mut stderr: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let ring = Arc::new(Mutex::new(VecDeque::new()));
        let (done, finished) = watch::channel(false);
        let sink = ring.clone();
        let task = tokio::spawn(async move {
            let mut chunk = vec![0_u8; STDERR_CHUNK];
            while let Ok(count @ 1..) = stderr.read(&mut chunk).await {
                let mut ring = sink.lock().unwrap_or_else(|poison| poison.into_inner());
                ring.extend(&chunk[..count]);
                let excess = ring.len().saturating_sub(STDERR_RING);
                ring.drain(..excess);
            }
            let _ = done.send(true);
        });
        Self {
            ring,
            finished,
            task,
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<u8> {
        let ring = self
            .ring
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        ring.iter().copied().collect()
    }

    pub(crate) async fn wait_finished(&self, limit: Duration) {
        let mut finished = self.finished.clone();
        let _ = tokio::time::timeout(limit, finished.wait_for(|done| *done)).await;
    }

    pub(crate) fn stop(&self) {
        self.task.abort();
    }

    pub(super) async fn stop_and_join(self) {
        self.stop();
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod stderr_tests {
    use super::*;

    #[tokio::test]
    async fn compact_diagnostics_mask_credentials_clipped_by_the_stderr_ring() {
        let prefix = "synthetic-prefix-";
        let suffix = "sensitive-fragment";
        let credential = format!("{prefix}{suffix}");
        let ordinary = "ordinary stderr line";
        let padding = "\n".repeat(STDERR_RING - suffix.len() - ordinary.len());
        let input = format!("{credential}{padding}{ordinary}");
        let mut drain = StderrDrain::from_reader(std::io::Cursor::new(input.into_bytes()));
        drain.finished.wait_for(|finished| *finished).await.unwrap();

        let shown = super::super::diagnostics::compact_stderr(&drain.snapshot(), &[credential])
            .expect("ordinary stderr remains visible");
        assert!(shown.contains(ordinary));
        assert!(!shown.contains(suffix));
    }
}

/// Serialized writes to the provider's stdin.
pub(crate) struct Writer {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
}

impl Writer {
    pub(crate) fn new(stdin: ChildStdin) -> Self {
        Self {
            stdin: tokio::sync::Mutex::new(Some(stdin)),
        }
    }

    pub(crate) async fn write_message(&self, message: &Value) -> io::Result<()> {
        let mut stdin = self.stdin.lock().await;
        let stdin = stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        write_line(stdin, message).await
    }

    /// Close stdin so the provider sees EOF.
    pub(crate) async fn close(&self) {
        drop(self.stdin.lock().await.take());
    }

    /// A JSON-RPC result; a closed pipe is logged, never an error.
    pub(crate) async fn result(&self, id: &Value, result: &Value) {
        let mut stdin = self.stdin.lock().await;
        match stdin.as_mut() {
            Some(stdin) => {
                let _ = write_rpc_result(stdin, id, result).await;
            }
            None => {
                tracing::debug!(target: "gobby.acp", "ACP client pipe closed while writing JSON-RPC response")
            }
        }
    }

    /// A JSON-RPC error; a closed pipe is logged, never an error.
    pub(crate) async fn error(&self, id: &Value, code: i64, message: &str) {
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        });
        let mut stdin = self.stdin.lock().await;
        match stdin.as_mut() {
            Some(stdin) => ignore_closed_pipe(write_line(stdin, &response).await),
            None => {
                tracing::debug!(target: "gobby.acp", "ACP client pipe closed while writing JSON-RPC response")
            }
        }
    }
}

async fn write_line(writer: &mut (impl AsyncWrite + Unpin), message: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

fn ignore_closed_pipe(result: io::Result<()>) {
    if let Err(error) = result {
        tracing::debug!(error_kind = ?error.kind(), "ACP client pipe closed while writing JSON-RPC response");
    }
}

/// Write `{"jsonrpc","id","result"}`; a closed pipe is not a client error.
pub(crate) async fn write_rpc_result(
    writer: &mut (impl AsyncWrite + Unpin),
    id: &Value,
    result: &Value,
) -> io::Result<()> {
    let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
    ignore_closed_pipe(write_line(writer, &response).await);
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub(crate) enum ShutdownStep {
    CloseStdin,
    Wait(Option<Duration>),
    Terminate,
    Kill,
}

/// EOF, wait, terminate, wait, kill, reap (`acp_client.py:945-975`).
pub(crate) const SHUTDOWN_STEPS: [ShutdownStep; 6] = shutdown_steps(STOP_GRACE);

pub(super) const fn shutdown_steps(stdin_grace: Duration) -> [ShutdownStep; 6] {
    [
        ShutdownStep::CloseStdin,
        ShutdownStep::Wait(Some(stdin_grace)),
        ShutdownStep::Terminate,
        ShutdownStep::Wait(Some(STOP_GRACE)),
        ShutdownStep::Kill,
        ShutdownStep::Wait(None),
    ]
}

/// The ladder's next step, or `None` once the process has exited or the steps are spent.
pub(crate) fn next_shutdown_step(
    steps: &mut impl Iterator<Item = ShutdownStep>,
    exited: bool,
) -> Option<ShutdownStep> {
    if exited { None } else { steps.next() }
}
