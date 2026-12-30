//! What health and startup progress say about the terminal host this daemon owns. Both carry
//! fixed texts; paths and raw errors go to the daemon log.

use std::sync::Arc;

use gobby_core::family::{StartupRecorder, degraded::DegradedServices};
use gobby_core::postgres_pool::Pool;
use gobby_core::startup_step::{StepOutcome, record};
use gobby_terminals::control::PROTOCOL_VERSION;
use gobby_terminals::host::{HostFailure, HostRecord, HostStatus};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::front_door::health::GtermHostHealth;
use crate::oneshot::status_read::datastores::HEALTH_TIMEOUT;

#[cfg(test)]
mod tests;

pub(crate) struct HostHealth {
    pub status: watch::Receiver<HostStatus>,
    pub record: Box<dyn Fn() -> HostRecord + Send + Sync>,
    pub pool: Arc<Pool>,
}

impl HostHealth {
    /// The `gterm_host` block, with the terminals counted now. `None` when they cannot be.
    pub async fn snapshot(&self) -> Option<GtermHostHealth> {
        let status = self.status.borrow().clone();
        let record = (self.record)();
        let epoch = record.last.as_ref().map(|host| host.epoch.clone());
        let (live, orphaned) = match &epoch {
            // Health clients wait `HEALTH_TIMEOUT` for the whole answer.
            Some(epoch) => match timeout(HEALTH_TIMEOUT / 2, count(&self.pool, epoch))
                .await
                .unwrap_or_else(|elapsed| Err(elapsed.into()))
            {
                Ok(counts) => counts,
                Err(error) => {
                    tracing::warn!(target: "gobby.daemon", "terminals of the host are not counted: {error:#}");
                    return None;
                }
            },
            None => (0, 0),
        };
        let failure = match &status {
            HostStatus::Unavailable(failure) => Some(failure),
            _ => None,
        };
        Some(GtermHostHealth {
            enabled: true,
            running: matches!(status, HostStatus::Ready(_)),
            adopted: record.last.as_ref().is_some_and(|host| host.adopted),
            host_epoch: epoch,
            protocol_version: record.last.as_ref().map(|_| PROTOCOL_VERSION),
            frame_protocol_version: record.frame_protocol_version,
            capabilities: record.capabilities,
            restart_count: record.spawned,
            backoff_seconds: record.backoff.as_secs_f64(),
            live_terminals: live,
            orphaned_terminals: orphaned,
            last_error: failure.map(|failure| class(failure).to_owned()),
            host_mismatch: failure
                .filter(|failure| {
                    matches!(
                        failure,
                        HostFailure::EpochRefused
                            | HostFailure::TokenMismatch
                            | HostFailure::PidMismatch
                            | HostFailure::ProtocolMismatch
                    )
                })
                .map(|failure| class(failure).to_owned()),
            failure_reason: failure.map(|failure| reason(failure).to_owned()),
        })
    }
}

/// The live and orphaned terminals of the host `epoch` names.
async fn count(pool: &Pool, epoch: &str) -> anyhow::Result<(usize, usize)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FILTER (WHERE state = 'live'),
                    count(*) FILTER (WHERE state = 'orphaned')
             FROM terminals WHERE host_epoch = $1",
            &[&epoch],
        )
        .await?;
    Ok((
        usize::try_from(row.get::<_, i64>(0))?,
        usize::try_from(row.get::<_, i64>(1))?,
    ))
}

/// The failure's fixed name. Its detail can hold a path or a raw error.
fn class(failure: &HostFailure) -> &'static str {
    match failure {
        HostFailure::EpochRefused => "epoch_refused",
        HostFailure::TokenMismatch => "token_mismatch",
        HostFailure::PidMismatch => "pid_mismatch",
        HostFailure::ProtocolMismatch => "protocol_mismatch",
        HostFailure::Authentication => "authentication_failure",
        HostFailure::PreAdoptionIo(_) => "pre_adoption_io",
        HostFailure::PostAdoptionIo(_) => "post_adoption_io",
        HostFailure::GtermMissing => "gterm_missing",
        HostFailure::HostStartTimeout => "host_start_timeout",
        HostFailure::Authority(_) => "epoch_authority",
        HostFailure::Stopped => "host_manager_stopped",
        HostFailure::UnsupportedPlatform => "unsupported_platform",
    }
}

/// The reason Python's clients know, `other` for the rest.
fn reason(failure: &HostFailure) -> &'static str {
    match failure {
        HostFailure::GtermMissing | HostFailure::HostStartTimeout | HostFailure::EpochRefused => {
            class(failure)
        }
        _ => "other",
    }
}

/// Records the first outcome of the host's start as a startup step, and keeps the degraded
/// mark in step with the host until its supervisor is gone.
pub(crate) async fn follow_host(
    mut status: watch::Receiver<HostStatus>,
    startup: &dyn StartupRecorder,
    degraded: &DegradedServices,
) {
    let mut recorded = false;
    let mut reported = None;
    loop {
        let seen = status.borrow_and_update().clone();
        let outcome = match &seen {
            HostStatus::Ready(_) => {
                degraded.clear("gterm_host");
                reported = None;
                Some(StepOutcome::Completed)
            }
            HostStatus::Unavailable(failure) => {
                degraded.mark("gterm_host");
                // Every retry reports again; the log names each new failure once.
                if reported.as_ref() != Some(failure) {
                    tracing::warn!(target: "gobby.daemon", "gdaemon terminal host: {failure}");
                    reported = Some(failure.clone());
                }
                Some(StepOutcome::Failed)
            }
            HostStatus::Starting | HostStatus::Stopped => None,
        };
        if let Some(outcome) = outcome
            && !recorded
        {
            recorded = true;
            record(startup, "terminals", "terminal_host", outcome);
        }
        if status.changed().await.is_err() {
            return;
        }
    }
}
