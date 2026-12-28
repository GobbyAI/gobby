use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::config::exact_key_default;
use gobby_core::family::FamilyContext;
use gobby_terminals::composer_ledger::saver::ComposerSaver;
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::host::HostOptions;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

use crate::wake_host::settle::{HostStream, host_streams};
use crate::wake_host::{ComposerFeed, NativeComposerLedger};

const INTERVAL: &str = "terminal_host.composer_ledger_save_interval_seconds";
const SERVICE: &str = "composer_ledger";
const LOG_TARGET: &str = "gobby.terminals.composer";

pub(super) struct ComposerOwner {
    pub(super) saver: Arc<ComposerSaver>,
    job: JoinHandle<()>,
    pending_status: Arc<PendingStatus>,
    /// The host events the feed forwards, until the settler takes them.
    pub(super) streams: Option<UnboundedReceiver<HostStream>>,
}

struct PendingStatus(Mutex<Option<FamilyContext>>);

impl PendingStatus {
    fn clear(&self) {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Finish clearing under the lock so Drop cannot leave a delayed clear behind.
        if let Some(ctx) = pending.take() {
            ctx.degraded().clear(SERVICE);
        }
    }
}

impl ComposerOwner {
    pub(super) async fn start(
        ctx: &FamilyContext,
        home: &Path,
        options: &HostOptions,
    ) -> Result<Self> {
        let storage = ctx
            .extension::<NativeComposerLedger>()
            .context("native composer ledger slot is missing")?;
        let values = ctx.config_epoch().active_values;
        let seconds = values
            .get(INTERVAL)
            .or_else(|| exact_key_default(INTERVAL))
            .and_then(serde_json::Value::as_f64)
            .filter(|seconds| (0.1..=30.0).contains(seconds))
            .with_context(|| format!("invalid {INTERVAL}"))?;
        let interval = Duration::from_secs_f64(seconds);
        let ledger = Arc::clone(&storage.0);
        let saver = ComposerSaver::pending(home, Arc::clone(&ledger)).await;
        let pending = match saver.try_acquire().await {
            Ok(()) => {
                ctx.degraded().clear(SERVICE);
                false
            }
            Err(error) => {
                ctx.degraded().mark(SERVICE);
                tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot ownership unavailable; waiting to retry");
                true
            }
        };
        let worker = Arc::clone(&saver);
        let pending_status = Arc::new(PendingStatus(Mutex::new(pending.then(|| ctx.clone()))));
        let worker_status = Arc::clone(&pending_status);
        let options = options.clone();
        let (mut forward, streams) = host_streams(SupervisorMode::Owner);
        let job = tokio::spawn(async move {
            if pending {
                loop {
                    tokio::time::sleep(options.health_interval).await;
                    if worker.try_acquire().await.is_ok() {
                        worker_status.clear();
                        tracing::info!(target: LOG_TARGET, "Composer snapshot ownership acquired");
                        break;
                    }
                }
            }
            tokio::join!(
                ComposerFeed::run_owned(&ledger, &options, &mut forward),
                worker.run_periodic(interval)
            );
        });
        Ok(Self {
            saver,
            job,
            pending_status,
            streams,
        })
    }

    pub(super) async fn stop(mut self) {
        self.close();
        let _ = (&mut self.job).await;
        self.saver.drained().await;
    }

    fn close(&self) {
        self.saver.close();
        self.job.abort();
        self.pending_status.clear();
    }
}

impl Drop for ComposerOwner {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests;
