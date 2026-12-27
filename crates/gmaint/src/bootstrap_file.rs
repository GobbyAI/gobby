//! The sidecar lock of the bootstrap file, waited for within a limit.
//!
//! Lock order: the managed-services lock first, then this one.

use std::path::Path;
use std::time::Duration;

use gobby_core::child::CancelSignal;
use gobby_core::durable_file::{FileLock, try_exclusive_file_lock};
use tokio::time::Instant;

const POLL: Duration = Duration::from_millis(50);

pub async fn lock(path: &Path, limit: Duration, cancel: &CancelSignal) -> Result<FileLock, String> {
    let deadline = Instant::now() + limit;
    loop {
        let attempt = try_exclusive_file_lock(path)
            .map_err(|error| format!("Could not take the bootstrap.yaml lock: {error}"))?;
        if let Some(lock) = attempt {
            return Ok(lock);
        }
        if cancel.is_cancelled() {
            return Err("Interrupted while waiting for the bootstrap.yaml lock".into());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out after {}s waiting for the bootstrap.yaml lock",
                limit.as_secs_f64()
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}
