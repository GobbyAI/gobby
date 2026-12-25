//! The read side of the endpoint health owner that the AI family's lifecycle holds.

use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::watch;

use super::endpoint_health::HealthRow;

/// A handle on the cached rows of the family's current endpoint health owner. Reading it
/// takes no lifecycle lock and runs no configuration or probe I/O.
#[derive(Clone, Default)]
pub struct EndpointRows(Arc<Mutex<Option<watch::Receiver<Vec<HealthRow>>>>>);

impl EndpointRows {
    /// Serve `owner`'s rows from now on, or none.
    pub(crate) fn follow(&self, owner: Option<watch::Receiver<Vec<HealthRow>>>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = owner;
    }

    /// The current owner's rows in configuration order, or none while no owner runs.
    pub fn snapshot(&self) -> Vec<HealthRow> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|rows| rows.borrow().clone())
            .unwrap_or_default()
    }
}
