use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use super::{
    ClientError, CodexClient, CodexClock, Process, ProtocolChild, Running, Shared, wait_for,
};
use crate::acp::claude::terminate;
use crate::child::StopLadder;

const GRACE: Duration = Duration::from_secs(5);

impl CodexClient {
    /// Disconnect and reap an app-server. Direct connections finish teardown on
    /// their own task. Supervised connections retain ownership until confirmed.
    pub async fn stop(&self) -> Result<(), ClientError> {
        if self.supervised {
            return self.stop_owned(None).await;
        }
        if let Some(running) = self.running.lock().await.take() {
            tokio::spawn(teardown(self.shared.clone(), running));
        }
        // The teardown drops the sender when it ends.
        let mut stopped = self.stopped.clone();
        while stopped.changed().await.is_ok() {}
        Ok(())
    }

    /// Stop an owned app-server tree. A cancelled or unconfirmed call leaves its
    /// process and sandbox cleanup available for a later attempt.
    pub async fn stop_serving(&self, deadline: Instant) -> Result<(), ClientError> {
        timeout_at(deadline, async {
            if self.supervised {
                self.stop_owned(Some(deadline)).await
            } else {
                self.stop().await
            }
        })
        .await
        .map_err(|_| ClientError::Timeout("Codex serving stop".into()))?
    }

    async fn stop_owned(&self, deadline: Option<Instant>) -> Result<(), ClientError> {
        let mut slot = self.running.lock().await;
        let Some(running) = slot.as_mut() else {
            return Ok(());
        };
        self.shared.disconnect();
        running.reader.abort();
        running.delivery.abort();
        let Some(Process {
            child: ProtocolChild::Supervised(child),
            ..
        }) = &mut running.process
        else {
            return Err(ClientError::Refused(
                "Codex process ownership is unconfirmed".into(),
            ));
        };
        let ladder = deadline.map_or_else(
            || StopLadder::graceful(GRACE, GRACE),
            |deadline| {
                StopLadder::immediate_force(deadline.saturating_duration_since(Instant::now()))
            },
        );
        child.stop_checked(ladder).await.map_err(io::Error::other)?;
        if let Some(running) = slot.take() {
            finish_owned(&self.shared, running).await;
        }
        Ok(())
    }
}

async fn finish_owned(shared: &Shared, running: Running) {
    let Running {
        process,
        reader,
        delivery,
        stopping,
    } = running;
    let _ = tokio::join!(reader, delivery);
    if let Some(mut tasks) = shared.take_tasks() {
        tasks.shutdown().await;
    }
    if let Some(Process {
        stderr, cleanup, ..
    }) = process
    {
        stderr.stop_and_join().await;
        drop(cleanup);
    }
    shared.writer.close().await;
    drop(stopping);
}

/// Direct clients keep their detached shutdown and original exit behavior.
async fn teardown(shared: Arc<Shared>, running: Running) {
    let Running {
        process,
        reader,
        delivery,
        stopping,
    } = running;
    shared.disconnect();
    reader.abort();
    delivery.abort();
    let _ = reader.await;
    if let Some(mut tasks) = shared.take_tasks() {
        tasks.shutdown().await;
    }
    match process {
        Some(Process {
            child: ProtocolChild::Direct(mut child),
            stderr,
            cleanup,
            ..
        }) => {
            if matches!(child.try_wait(), Ok(None)) {
                terminate(&mut child);
            }
            // One wait covers the child and the cancelled callback.
            let ended = wait_for(CodexClock::ForcedClose, async {
                let _ = tokio::join!(child.wait(), delivery);
            });
            if ended.await.is_err() {
                // Python kills here without reaping; the native client also reaps.
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            stderr.stop_and_join().await;
            drop(cleanup);
        }
        Some(Process {
            child: ProtocolChild::Supervised(mut child),
            stderr,
            mut cleanup,
            ..
        }) => {
            let cleanup = cleanup.0.take();
            let stopped = child
                .finish_watched_stop(StopLadder::immediate_force(GRACE))
                .await
                .is_ok();
            stderr.stop_and_join().await;
            if stopped && let Some(cleanup) = cleanup {
                cleanup();
            }
        }
        None => {
            let _ = wait_for(CodexClock::ForcedClose, delivery).await;
        }
    }
    shared.writer.close().await;
    drop(stopping);
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        self.shared.disconnect();
        // A teardown that has started finishes by itself.
        if let Some(running) = self.running.get_mut().take() {
            if let Some(runtime) = running
                .process
                .as_ref()
                .and_then(|process| process.cleanup_runtime.clone())
            {
                runtime.spawn(teardown(self.shared.clone(), running));
                return;
            }
            running.reader.abort();
            running.delivery.abort();
            if let Some(process) = &running.process {
                process.stderr.stop();
            }
        }
        drop(self.shared.take_tasks());
    }
}
