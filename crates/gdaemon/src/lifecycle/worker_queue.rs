//! How many calls wait for the worker, read once per daemon process.

use std::ops::RangeInclusive;
use std::sync::{Arc, OnceLock};

use gobby_core::config::exact_key_default;
use serde_json::Value;

/// The configuration key of the worker's queue size.
pub const CAPACITY_KEY: &str = "python_worker.queue_capacity";

/// The sizes the key accepts, as its registry entry declares them.
const SIZES: RangeInclusive<usize> = 1..=64;

/// The queue size every worker generation of this process uses. Startup readiness stores it
/// before the first worker attaches.
#[derive(Clone, Default)]
pub struct QueueCapacity(Arc<OnceLock<usize>>);

impl QueueCapacity {
    /// Takes the key's stored JSON text, or its absence, for this process. The first value
    /// stands. The refusal never repeats the stored text.
    pub fn store(&self, raw: Option<&str>) -> Result<(), String> {
        let size = match raw {
            Some(raw) => serde_json::from_str(raw).ok().as_ref().and_then(size_of),
            None => registry_default(),
        }
        .ok_or_else(|| {
            format!(
                "Invalid worker setting {CAPACITY_KEY}: use a whole number from {} to {}",
                SIZES.start(),
                SIZES.end()
            )
        })?;
        let _ = self.0.set(size);
        Ok(())
    }

    /// The stored size, or the registry default for a supervisor no readiness prepared.
    pub fn get(&self) -> usize {
        self.0
            .get()
            .copied()
            .or_else(registry_default)
            .expect("the compiled registry declares a queue size in range")
    }
}

fn registry_default() -> Option<usize> {
    exact_key_default(CAPACITY_KEY).and_then(size_of)
}

/// A JSON integer inside [`SIZES`].
fn size_of(value: &Value) -> Option<usize> {
    let size = usize::try_from(value.as_u64()?).ok()?;
    SIZES.contains(&size).then_some(size)
}

#[cfg(test)]
mod tests;
