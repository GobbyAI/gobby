use std::time::{Duration, Instant};

use gobby_core::domain_error::DomainError;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::executor::ShellResult;
use crate::output_files::OutputFiles;

#[cfg(unix)]
mod unix;

/// The native Windows implementation will supply the same owned process-tree boundary.
pub(super) async fn run(
    config: &Value,
    files: &OutputFiles,
    run_id: Uuid,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
    stop_deadline: watch::Receiver<Option<Instant>>,
) -> Result<ShellResult, DomainError> {
    #[cfg(unix)]
    {
        unix::run(config, files, run_id, stop, drain_grace, stop_deadline).await
    }
    #[cfg(not(unix))]
    {
        let _ = (config, files, run_id, stop, drain_grace, stop_deadline);
        Err(DomainError::new(
            gobby_core::domain_error::DomainErrorClass::Unavailable,
            "native cron shell actions are unsupported on this platform",
        ))
    }
}
