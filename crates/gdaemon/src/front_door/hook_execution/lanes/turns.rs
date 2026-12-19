//! The turn reducer lane: the turn composer. Each turn transition runs through the native
//! reducer, and the composer ledger's half goes to the Python worker, whose ledger is the one
//! authority while it runs.

use std::sync::Arc;

use gobby_sessions::status_sink_from;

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
    Arc::new(worker::WorkerTurnComposer::new(
        Arc::clone(&handles.pool),
        (*handles.worker_ops).clone(),
        status,
    ))
}
