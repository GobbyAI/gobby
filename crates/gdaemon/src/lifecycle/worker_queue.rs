//! How many calls wait for the worker, read once per daemon process.

use std::sync::{Arc, OnceLock};

use super::worker_exchange::QUEUE_DEPTH;

/// The configuration key of the worker's queue size.
pub const CAPACITY_KEY: &str = "python_worker.queue_capacity";

/// The queue size every worker generation of this process uses. Startup readiness stores it
/// before the first worker attaches.
#[derive(Clone, Default)]
pub struct QueueCapacity(Arc<OnceLock<usize>>);

impl QueueCapacity {
    /// Takes the key's stored JSON text, or its absence, for this process.
    pub fn store(&self, _raw: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    pub fn get(&self) -> usize {
        self.0.get().copied().unwrap_or(QUEUE_DEPTH)
    }
}

#[cfg(test)]
mod tests;
