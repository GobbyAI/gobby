//! The shared turn reducer and the composer operations of the selected terminal owner.

use std::sync::Arc;
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_agents::attention::AttentionStore;
use gobby_core::family::ConfigEpoch;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_core::postgres_pool::Pool;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use tokio::sync::watch;

use super::{LaneHandles, TurnComposer};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::codex_window_code::LinkedSubmit;
use crate::wake_host::NativeComposerLedger;

#[cfg(test)]
#[path = "turns/tests.rs"]
mod tests;
mod worker;

/// The composer over serve's pool and worker, with the daemon's status sink: each status change
/// is published, handed to the status worker, and fences the activity pulse.
pub(super) fn composer(handles: &LaneHandles) -> Arc<dyn TurnComposer> {
    build_composer(handles, None)
}

pub(super) fn native_composer(
    handles: &LaneHandles,
    ledger: Option<Arc<NativeComposerLedger>>,
) -> Arc<dyn TurnComposer> {
    build_composer(
        handles,
        Some(worker::NativeLedger::new(
            handles.hub,
            ledger,
            Arc::clone(&handles.attention),
        )),
    )
}

/// Settles the prompts that printed codes answered, in the composer ledger this daemon owns.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn linked_submit(
    pool: Arc<Pool>,
    machine: uuid::Uuid,
    ledger: Arc<NativeComposerLedger>,
    attention: Arc<AttentionStore>,
) -> Arc<dyn LinkedSubmit> {
    let native = worker::NativeLedger::new(machine, Some(ledger), attention);
    Arc::new(worker::LinkedLedger { pool, native })
}

fn build_composer(
    handles: &LaneHandles,
    native: Option<worker::NativeLedger>,
) -> Arc<dyn TurnComposer> {
    let status = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let (hub, user_home) = (handles.hub, handles.user_home.clone());
    let config = handles.config.clone();
    Arc::new(
        worker::WorkerTurnComposer::new(
            Arc::clone(&handles.pool),
            (*handles.worker_ops).clone(),
            status,
            Arc::new(move || {
                let folders = TranscriptFolders::new(&user_home, Some(&config.borrow()));
                Some(HubTranscripts { hub, folders })
            }),
        )
        .waiting(submit_wait(handles.config.clone()))
        .with_native(native),
    )
}

/// The live `hooks.composer_submit_wait_seconds`, or its default for a value out of range.
fn submit_wait(config: watch::Receiver<ConfigEpoch>) -> worker::SubmitWait {
    Arc::new(move || {
        let seconds = config
            .borrow()
            .active_values
            .get("hooks.composer_submit_wait_seconds")
            .and_then(serde_json::Value::as_f64)
            .filter(|seconds| *seconds > 0.0 && *seconds <= 600.0);
        Duration::from_secs_f64(seconds.unwrap_or(120.0))
    })
}

/// The real composer with no worker, for the recorded replay: the reducer runs, and each
/// composer op logs its fixed warning and succeeds. It holds no transcripts, so no queued prompt.
#[cfg(test)]
pub(crate) fn composer_without_worker(
    pool: Arc<gobby_core::postgres_pool::Pool>,
    status: gobby_sessions::mutate::StatusSink,
) -> impl TurnComposer {
    let no_worker: crate::lifecycle::worker_ops::WorkerOps =
        crate::lifecycle::worker_ops::WorkerOps::new(tokio::sync::watch::channel(None).1);
    worker::WorkerTurnComposer::new(pool, no_worker, status, Arc::new(|| None))
}
