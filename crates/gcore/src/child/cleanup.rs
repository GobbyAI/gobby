//! Runtime-independent pieces of a one-shot run: the cleanup duty that owns a launched tree, the
//! output readers and the bounded retention of what they read.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use super::platform::OneShot;
use super::run::{Capture, Captured, ChildError, Cleanup, StopLadder};
use super::staged::LineTap;

const READ_CHUNK: usize = 64 * 1024;

/// One output stream as the platform launched it.
pub(super) enum Output {
    /// A pipe the run drains until its end.
    Pipe(File),
    /// An unlinked spool file the child writes; the run reads its extent when it returns.
    #[cfg_attr(
        windows,
        expect(
            dead_code,
            reason = "Windows returns at end of output, so it never spools"
        )
    )]
    Spool(File),
}

/// The parent's ends of the child's standard streams.
pub(super) struct Streams {
    pub(super) stdin: Option<File>,
    pub(super) stdout: Output,
    pub(super) stderr: Output,
}

/// The owned tree of a launched run. Until it is released or stopped, dropping it moves the
/// stop ladder to a detached thread that keeps the reap duty past any budget.
pub(super) struct Duty {
    tree: Option<OneShot>,
    ladder: StopLadder,
}

impl Duty {
    pub(super) fn new(tree: OneShot, ladder: StopLadder) -> Self {
        Self {
            tree: Some(tree),
            ladder,
        }
    }

    /// Resolves when the leader exits; the leader stays waitable.
    pub(super) fn exit_watch(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        if let Some(waiter) = self.tree.as_ref().map(OneShot::exit_waiter) {
            let _ = std::thread::Builder::new()
                .name("child-exit".into())
                .spawn(move || {
                    if waiter.wait() {
                        let _ = sender.send(());
                    }
                });
        }
        receiver
    }

    /// Settle the exited leader and report its status. A `leader_only` return reaps the leader
    /// and leaves its tree unsignalled. Otherwise the ladder stops whatever of the tree outlived
    /// the leader, before the reap, so the leader still holds its group.
    pub(super) async fn settle(&mut self, leader_only: bool) -> (Option<ExitStatus>, Cleanup) {
        if !leader_only {
            return self.halt().await;
        }
        let Some(mut tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        (tree.reap(), Cleanup::LeaderOnly)
    }

    /// Run the ladder on its own thread. A dropped caller leaves that thread running.
    pub(super) async fn stop(&mut self) -> Cleanup {
        self.halt().await.1
    }

    #[cfg(unix)]
    pub(super) async fn terminate_and_wait(&mut self) -> (Option<ExitStatus>, Cleanup) {
        let Some(tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        match tokio::task::spawn_blocking(move || tree.terminate_and_wait()).await {
            Ok(Some(status)) => (Some(status), Cleanup::LeaderOnly),
            _ => (None, Cleanup::Unconfirmed),
        }
    }

    async fn halt(&mut self) -> (Option<ExitStatus>, Cleanup) {
        let Some(tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        let (sender, receiver) = oneshot::channel();
        dispose(tree, self.ladder, Some(sender));
        receiver.await.unwrap_or((None, Cleanup::Unconfirmed))
    }
}

impl Drop for Duty {
    fn drop(&mut self) {
        if let Some(tree) = self.tree.take() {
            dispose(tree, self.ladder, None);
        }
    }
}

/// What a stop reports: the leader's status once reaped, and whether the budget confirmed it.
type Stopped = (Option<ExitStatus>, Cleanup);

/// Stop `tree` on a detached thread, report the leader's status and whether the budget confirmed
/// the stop, and keep reaping after an overrun. If no thread can start, the caller's thread does
/// the work.
fn dispose(tree: OneShot, ladder: StopLadder, report: Option<oneshot::Sender<Stopped>>) {
    let slot = Arc::new(Mutex::new(Some((tree, report))));
    let worker = Arc::clone(&slot);
    let started = std::thread::Builder::new()
        .name("child-cleanup".into())
        .spawn(move || dispose_now(&worker, ladder));
    if started.is_err() {
        dispose_now(&slot, ladder);
    }
}

type Pending = Mutex<Option<(OneShot, Option<oneshot::Sender<Stopped>>)>>;

fn dispose_now(slot: &Pending, ladder: StopLadder) {
    let taken = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some((mut tree, report)) = taken else {
        return;
    };
    let confirmed = tree.stop(ladder);
    if let Some(report) = report {
        let cleanup = if confirmed {
            Cleanup::Confirmed
        } else {
            Cleanup::Unconfirmed
        };
        let _ = report.send((tree.reap(), cleanup));
    }
    if !confirmed {
        tree.finish();
    }
}

/// What has been kept of one stream so far.
struct Kept {
    capture: Capture,
    bytes: VecDeque<u8>,
    total: u64,
    failed: bool,
}

impl Kept {
    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        match self.capture {
            Capture::Head(limit) => {
                let room = limit.saturating_sub(self.bytes.len()).min(chunk.len());
                self.bytes.extend(&chunk[..room]);
            }
            Capture::Tail(limit) => {
                self.bytes.extend(chunk);
                let excess = self.bytes.len().saturating_sub(limit);
                self.bytes.drain(..excess);
            }
            Capture::Uncapped => self.bytes.extend(chunk),
        }
    }
}

/// One stream's retention: a reader thread drains a pipe into it, or a spool is read at the end.
pub(super) struct Retained {
    kept: Arc<Mutex<Kept>>,
    ended: watch::Receiver<bool>,
    spool: Option<File>,
}

impl Retained {
    pub(super) fn start(output: Output, capture: Capture, tap: Option<LineTap>) -> Self {
        let kept = Arc::new(Mutex::new(Kept {
            capture,
            bytes: VecDeque::new(),
            total: 0,
            failed: false,
        }));
        let (sender, ended) = watch::channel(false);
        let spool = match output {
            Output::Spool(file) => {
                let _ = sender.send(true);
                Some(file)
            }
            Output::Pipe(pipe) => {
                let reader = Arc::clone(&kept);
                let started = std::thread::Builder::new()
                    .name("child-output".into())
                    .spawn(move || drain(pipe, &reader, &sender, tap));
                if started.is_err() {
                    lock(&kept).failed = true;
                }
                None
            }
        };
        Self { kept, ended, spool }
    }

    /// Resolves when the stream reached its end (or its reader stopped).
    pub(super) async fn ended(&self) {
        let mut ended = self.ended.clone();
        let _ = ended.wait_for(|ended| *ended).await;
    }

    /// The kept bytes, the total and whether reading failed.
    fn snapshot(&self) -> (Vec<u8>, u64, bool) {
        if let Some(spool) = &self.spool {
            let capture = lock(&self.kept).capture;
            return match read_spool(spool, capture) {
                Ok((bytes, total)) => (bytes, total, false),
                Err(_) => (Vec::new(), 0, true),
            };
        }
        let kept = lock(&self.kept);
        (
            kept.bytes.iter().copied().collect(),
            kept.total,
            kept.failed,
        )
    }
}

fn lock(kept: &Mutex<Kept>) -> std::sync::MutexGuard<'_, Kept> {
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}

fn drain(
    mut pipe: File,
    kept: &Mutex<Kept>,
    ended: &watch::Sender<bool>,
    mut tap: Option<LineTap>,
) {
    let mut buffer = vec![0_u8; READ_CHUNK];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if let Some(tap) = &mut tap {
                    tap.observe(&buffer[..read]);
                }
                lock(kept).push(&buffer[..read]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                lock(kept).failed = true;
                break;
            }
        }
    }
    drop(tap);
    let _ = ended.send(true);
}

/// The observed extent of a spool: its kept bytes under `capture` and its length.
fn read_spool(spool: &File, capture: Capture) -> std::io::Result<(Vec<u8>, u64)> {
    let mut spool = spool;
    let total = spool.metadata()?.len();
    let (start, limit) = match capture {
        Capture::Head(limit) => (0, limit as u64),
        Capture::Tail(limit) => (total.saturating_sub(limit as u64), limit as u64),
        Capture::Uncapped => (0, total),
    };
    spool.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    spool
        .take(limit.min(total - start))
        .read_to_end(&mut bytes)?;
    Ok((bytes, total))
}

/// Wait up to `wait` for both streams to end, then take what each kept.
pub(super) async fn finish_readers(
    stdout: &Retained,
    stderr: &Retained,
    wait: Duration,
) -> Captured {
    let _ = tokio::time::timeout(wait, async {
        tokio::join!(stdout.ended(), stderr.ended());
    })
    .await;
    let (stdout, stdout_total, stdout_failed) = stdout.snapshot();
    let (stderr, stderr_total, stderr_failed) = stderr.snapshot();
    Captured {
        stdout,
        stderr,
        stdout_total,
        stderr_total,
        io: (stdout_failed || stderr_failed).then_some(ChildError::IoFailed),
    }
}
