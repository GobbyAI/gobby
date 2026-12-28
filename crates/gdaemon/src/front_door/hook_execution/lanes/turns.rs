//! The turn reducer lane: the turn composer. Each turn transition runs through the native
//! reducer, and the composer ledger's half goes to the Python worker, whose ledger is the one
//! authority while it runs.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use tokio::sync::watch;

use super::{LaneHandles, TurnComposer};

#[cfg(test)]
#[path = "turns/tests.rs"]
mod tests;
mod worker;

/// The composer over serve's pool and worker, with the daemon's status sink: each status change
/// is published, handed to the status worker, and fences the activity pulse.
pub(super) fn composer(handles: &LaneHandles) -> Arc<dyn TurnComposer> {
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
        .waiting(submit_wait(handles.config.clone())),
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
