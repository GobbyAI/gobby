//! Dormant owner binding for managed resume finalization.

use std::time::Duration;

use gobby_agents::runs::RunRowRead;
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::managed::{FinalizationFailure, ManagedRunOwner, ManagedRunState},
};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::lifecycle::{
    worker_channel::WorkerLink,
    worker_handshake::WorkerChannel,
    worker_ops::{OpError, WorkerOps},
};

const FINALIZE_OP: &str = "finalize_resume_handoff";
const FINALIZE_WAIT: Duration = Duration::from_secs(5);

/// Reads through the run owner and finalizes through the worker until AG-WAIT takes over.
pub struct ManagedResumeOwner<'a, C = WorkerLink> {
    pool: &'a Pool,
    runs: &'a dyn RunRowRead,
    worker: &'a WorkerOps<C>,
}

impl<'a, C> ManagedResumeOwner<'a, C> {
    pub fn new(pool: &'a Pool, runs: &'a dyn RunRowRead, worker: &'a WorkerOps<C>) -> Self {
        Self { pool, runs, worker }
    }
}

impl<C: WorkerChannel + Send + 'static> ManagedRunOwner for ManagedResumeOwner<'_, C> {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
        Box::pin(async move {
            let run_id =
                Uuid::parse_str(run_id).map_err(|_| DispatchError::ManagedRunRetryable {
                    reason: "managed hook run identity is invalid".into(),
                })?;
            let row = self
                .pool
                .read_snapshot(async |tx| self.runs.run_row(tx, run_id).await)
                .await
                .map_err(|_| DispatchError::ManagedRunRetryable {
                    reason: "managed hook run could not be read".into(),
                })?;
            Ok(row.map(|row| {
                let metadata = row.resume_metadata_json.unwrap_or(Value::Null);
                match metadata
                    .get("daemon_stop_resume_phase")
                    .and_then(Value::as_str)
                {
                    Some("launch_requested" | "runtime_persisted") => {
                        ManagedRunState::Provisional {
                            original_run_id: metadata
                                .get("resumed_from_run_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        }
                    }
                    _ => ManagedRunState::Durable,
                }
            }))
        })
    }

    fn finalize_resume<'a>(
        &'a self,
        original_run_id: &'a str,
        successor_run_id: &'a str,
        child_session_id: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
        Box::pin(async move {
            let params = json!({
                "original_run_id": original_run_id,
                "successor_run_id": successor_run_id,
                "child_session_id": child_session_id,
            });
            let result = self
                .worker
                .under_lease(self.pool)
                .invoke_bounded(FINALIZE_OP, params, Instant::now() + FINALIZE_WAIT)
                .await;
            let error_class = match result {
                Ok(Value::Null) => return Ok(()),
                Ok(_) => "malformed_reply",
                Err(OpError::Deadline) => "deadline",
                Err(OpError::OpFailed(_)) => "op_failed",
                Err(_) => "worker_unavailable",
            };
            Err(FinalizationFailure { error_class })
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::{finalize_for_worker_test, seed_resume_worker_test};
