use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use gobby_core::child::{
    ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio::time::Instant;

use super::super::connect_task::{ConnectCancel, ConnectTask};
use super::super::state::STOP_LIMIT;
use super::launch::{Prepared, SandboxCleanup};
use crate::turn_output::TurnStreamError;

const RECORD_LIMIT: usize = 16 * 1024 * 1024;

fn stop_ladder() -> StopLadder {
    StopLadder::immediate_force(Duration::from_secs(1))
}

pub(super) struct Process {
    child: OwnedChild,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    pub(super) confirmed: Option<String>,
    pub(super) persona: Option<String>,
    _cleanup: SandboxCleanup,
    #[cfg(test)]
    fail_stop_once: bool,
}

impl Process {
    pub(super) async fn spawn(
        prepared: Prepared,
        watchdog: &Path,
        confirmed: Option<String>,
        persona: Option<String>,
    ) -> Option<Self> {
        if !watchdog.is_absolute() {
            return None;
        }
        let spec = ChildSpec::new(prepared.program, prepared.cwd)
            .args(prepared.args)
            .env(
                prepared.environment,
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay: Default::default(),
                },
            )
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stop(stop_ladder());
        let mut child = OwnedChild::spawn(
            spec,
            OwnerLoss::ReapTree {
                watchdog: Watchdog::new(watchdog),
            },
        )
        .await
        .ok()?;
        Some(Self {
            stdin: child.take_stdin(),
            stdout: child.take_stdout().map(BufReader::new),
            child,
            confirmed,
            persona,
            _cleanup: prepared.cleanup,
            #[cfg(test)]
            fail_stop_once: false,
        })
    }

    pub(super) fn has_prompt_pipes(&self) -> bool {
        self.stdin.is_some() && self.stdout.is_some()
    }

    pub(super) fn ready_for_prompt(&mut self) -> bool {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return false;
        }
        let Some(stdout) = self.stdout.as_mut() else {
            return false;
        };
        let mut cx = Context::from_waker(Waker::noop());
        let mut inspected = 0;
        loop {
            match Pin::new(&mut *stdout).poll_fill_buf(&mut cx) {
                Poll::Pending => return true,
                Poll::Ready(Ok(bytes))
                    if !bytes.is_empty() && bytes.iter().all(u8::is_ascii_whitespace) =>
                {
                    let count = bytes.len();
                    inspected += count;
                    stdout.consume(count);
                    if inspected >= RECORD_LIMIT {
                        return false;
                    }
                }
                Poll::Ready(_) => return false,
            }
        }
    }

    pub(super) async fn write_prompt(&mut self, prompt: &[u8]) -> Result<(), TurnStreamError> {
        if !self.ready_for_prompt() {
            return Err(TurnStreamError::Connection);
        }
        let stdin = self.stdin.as_mut().ok_or(TurnStreamError::Connection)?;
        stdin.write_all(prompt).await.map_err(connection)?;
        stdin.flush().await.map_err(connection)
    }

    pub(super) async fn read_record(
        &mut self,
        record: &mut Vec<u8>,
    ) -> Result<(), TurnStreamError> {
        let stdout = self.stdout.as_mut().ok_or(TurnStreamError::Connection)?;
        record.clear();
        loop {
            let bytes = stdout.fill_buf().await.map_err(connection)?;
            if bytes.is_empty() {
                return Err(TurnStreamError::Connection);
            }
            let end = bytes.iter().position(|byte| *byte == b'\n');
            let count = end.map_or(bytes.len(), |position| position + 1);
            if record.len() + count > RECORD_LIMIT {
                return Err(TurnStreamError::Connection);
            }
            record.extend_from_slice(&bytes[..count]);
            stdout.consume(count);
            if end.is_some() {
                return Ok(());
            }
        }
    }

    async fn stop(&mut self, deadline: Option<Instant>) -> Result<(), TurnStreamError> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_stop_once) {
            return Err(TurnStreamError::Connection);
        }
        if self.stdin.take().is_some() && deadline.is_none() {
            // An idle stream-json child can leave normally after stdin closes.
            let _ = tokio::time::timeout(Duration::from_millis(250), self.child.wait()).await;
        }
        let ladder = deadline.map_or_else(stop_ladder, |deadline| {
            StopLadder::immediate_force(deadline.saturating_duration_since(Instant::now()))
        });
        let deadline = deadline.unwrap_or_else(|| Instant::now() + STOP_LIMIT);
        tokio::time::timeout_at(deadline, self.child.stop_checked(ladder))
            .await
            .map_err(connection)?
            .map_err(connection)
    }
}

fn connection<E>(_error: E) -> TurnStreamError {
    TurnStreamError::Connection
}

pub(super) struct Slot {
    process: Arc<Mutex<Option<Process>>>,
    cancel: watch::Sender<bool>,
    serving_stop: ConnectCancel,
    launch_cancel: ConnectCancel,
    launch: Mutex<ConnectTask<Option<Process>>>,
}

impl Slot {
    pub(super) fn launch<F>(spawn: impl FnOnce(ConnectCancel) -> F) -> Self
    where
        F: Future<Output = Option<Process>> + Send + 'static,
    {
        let launch_cancel = ConnectCancel::new();
        let mut launch = ConnectTask::default();
        launch.spawn(spawn(launch_cancel.clone()));
        Self {
            process: Arc::new(Mutex::new(None)),
            cancel: watch::Sender::new(false),
            serving_stop: ConnectCancel::new(),
            launch_cancel,
            launch: Mutex::new(launch),
        }
    }

    async fn join_launch(&self, process: &mut Option<Process>) -> Result<(), TurnStreamError> {
        if let Some(connected) = self.launch.lock().await.join().await.map_err(connection)? {
            *process = connected;
        }
        Ok(())
    }

    pub(super) async fn finish_launch(&self) -> Result<bool, TurnStreamError> {
        let mut process = self.process.lock().await;
        self.join_launch(&mut process).await?;
        Ok(!self.launch_cancelled() && process.as_ref().is_some_and(Process::has_prompt_pipes))
    }

    pub(super) fn launch_cancelled(&self) -> bool {
        self.launch_cancel.is_cancelled()
    }

    pub(super) fn needs_launch(&self) -> bool {
        if *self.cancel.borrow() {
            return true;
        }
        self.process
            .try_lock()
            .is_ok_and(|mut process| !process.as_mut().is_some_and(Process::ready_for_prompt))
    }

    pub(super) async fn begin(&self) -> Option<(Active, watch::Receiver<bool>)> {
        let process = self.process.clone().lock_owned().await;
        let cancel = self.cancel.subscribe();
        if process.is_none() || *cancel.borrow() {
            return None;
        }
        Some((
            Active {
                process: Some(process),
                cancel: self.cancel.clone(),
                serving_stop: self.serving_stop.clone(),
            },
            cancel,
        ))
    }

    pub(super) async fn stop(&self, deadline: Option<Instant>) -> Result<(), TurnStreamError> {
        if deadline.is_some() {
            self.serving_stop.cancel();
        }
        self.launch_cancel.cancel();
        self.cancel.send_replace(true);
        let mut process = self.process.lock().await;
        self.join_launch(&mut process).await?;
        stop_process(&mut process, deadline).await
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn fail_next_stop(&self) {
        self.process.lock().await.as_mut().unwrap().fail_stop_once = true;
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn owns_child(&self) -> bool {
        self.process.lock().await.is_some()
    }
}

pub(super) struct Active {
    process: Option<OwnedMutexGuard<Option<Process>>>,
    cancel: watch::Sender<bool>,
    serving_stop: ConnectCancel,
}

impl Active {
    pub(super) fn process(&mut self) -> &mut Process {
        self.process
            .as_deref_mut()
            .and_then(Option::as_mut)
            .expect("active AGY process")
    }

    pub(super) fn keep(mut self) {
        self.process.take();
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(mut guard) = self.process.take() {
            self.cancel.send_replace(true);
            let serving_stop = self.serving_stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    () = serving_stop.cancelled() => {}
                    _ = stop_process(&mut guard, None) => {}
                }
            });
        }
    }
}

async fn stop_process(
    process: &mut Option<Process>,
    deadline: Option<Instant>,
) -> Result<(), TurnStreamError> {
    if let Some(child) = process.as_mut() {
        child.stop(deadline).await?;
        // Keep ownership and sandbox cleanup armed on any unconfirmed stop.
        *process = None;
    }
    Ok(())
}
