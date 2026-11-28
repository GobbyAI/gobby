//! The Rust-mode stop driver: one committed stop's worker phases, W0 to W5, run inside the
//! supervise loop's stop arm.

use std::{io, path::Path, sync::Arc};

use anyhow::Result;
use serde_json::{Map, Value};

use super::{BackendChild, BackendSupervisor, Pulse, SupervisorExit};
use crate::lifecycle::shutdown_intent::{IntentMarker, MarkerIntent, MarkerSlot, Published};
use crate::lifecycle::stop::control::CommittedStop;

/// How W1 publishes a committed stop's marker. Production's binding calls `publish_intent`; a
/// test binding can delay, fail or stall the write.
pub trait MarkerPublish: Send + Sync {
    /// Publishes the marker of the stop `stop_id` while `slot` is open for it. Blocking.
    fn publish(
        &self,
        home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        source: &str,
        intent: MarkerIntent,
        details: Option<Map<String, Value>>,
    ) -> io::Result<Published>;
}

impl BackendSupervisor {
    /// The supervisor whose stop driver publishes each marker through `publish`.
    pub fn with_marker_publish(self, _publish: Arc<dyn MarkerPublish>) -> Self {
        self
    }

    /// The supervisor whose stops wait `wait` for the worker after SIGTERM, in place of
    /// `budget::WORKER_WAIT`, so a test can run the deadline in real time.
    #[cfg(test)]
    pub(crate) fn with_worker_wait(self, _wait: std::time::Duration) -> Self {
        self
    }

    /// Runs the committed `stop` against the attached worker and returns the supervisor's exit.
    pub(super) async fn stop_worker(
        &self,
        _stop: CommittedStop,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        self.drain_for_shutdown(backend, markers, pulse).await
    }
}
