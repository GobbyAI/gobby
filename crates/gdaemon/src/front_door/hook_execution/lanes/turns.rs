//! The turn reducer lane: the turn composer. Each turn transition runs through the native
//! reducer, and the composer ledger's half goes to the Python worker, whose ledger is the one
//! authority while it runs.

use std::sync::Arc;

use gobby_sessions::mutate::StatusSink;

use super::{LaneHandles, TurnComposer};

#[cfg(test)]
#[path = "turns/tests.rs"]
mod tests;
mod worker;

pub(super) fn composer(handles: &LaneHandles) -> Arc<dyn TurnComposer> {
    let status: StatusSink = Arc::new(|_| {});
    Arc::new(worker::WorkerTurnComposer::new(
        Arc::clone(&handles.pool),
        (*handles.worker_ops).clone(),
        status,
    ))
}
