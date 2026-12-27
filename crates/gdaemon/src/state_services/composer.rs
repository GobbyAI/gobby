use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::family::FamilyContext;
use gobby_terminals::composer_ledger::saver::ComposerSaver;
use gobby_terminals::host::HostOptions;
use tokio::task::JoinHandle;

use crate::wake_host::{ComposerFeed, NativeComposerLedger};

#[cfg(test)]
mod tests;

const INTERVAL: &str = "terminal_host.composer_ledger_save_interval_seconds";

pub(super) struct ComposerOwner {
    pub(super) saver: Arc<ComposerSaver>,
    feed: ComposerFeed,
    periodic: JoinHandle<()>,
}

impl ComposerOwner {
    pub(super) async fn start(ctx: &FamilyContext, home: &Path, options: &HostOptions) -> Result<Self> {
        let storage = ctx
            .extension::<NativeComposerLedger>()
            .context("native composer ledger slot is missing")?;
        let values = ctx.config_epoch().active_values;
        let seconds = values
            .get(INTERVAL)
            .map_or(Some(1.0), serde_json::Value::as_f64)
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.1)
            .with_context(|| format!("invalid {INTERVAL}"))?;
        let saver = ComposerSaver::acquire(home, Arc::clone(&storage.0))
            .await
            .context("acquire native composer snapshot ownership")?;
        let periodic = saver.start_periodic(seconds)?;
        let feed = ComposerFeed::owned(Arc::clone(&storage.0), options.clone());
        Ok(Self { saver, feed, periodic })
    }

    pub(super) async fn stop(mut self) {
        self.saver.close();
        self.periodic.abort();
        self.feed.stop().await;
        let _ = (&mut self.periodic).await;
        self.saver.drained().await;
    }
}

impl Drop for ComposerOwner {
    fn drop(&mut self) {
        self.saver.close();
        self.periodic.abort();
    }
}
