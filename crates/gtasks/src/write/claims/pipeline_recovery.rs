//! Stale pipeline claim release and the session liveness policy it shares with the heartbeat.

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::release_locked;
use crate::write::dispatch_mutex::{
    DispatchLease, DispatchMutexRow, acquire_dispatch_lease_in, clear_dispatch_mutex_by_run_in,
};
use crate::write::{WriteError, column};

/// Interactive turn-ended sessions and protected sessions still own their work.
pub fn pipeline_session_is_live(status: Option<&str>, agent_depth: i32) -> bool {
    matches!(
        status,
        Some(
            "active" | "interrupted" | "awaiting_input" | "awaiting_approval" | "awaiting_handoff"
        )
    ) || (agent_depth == 0 && matches!(status, Some("idle" | "paused" | "waiting")))
}

/// Recheck the claim, its owner and the task's active runs under the locks used to release it.
pub async fn release_stale_pipeline_claim(
    pool: &Pool,
    task_id: Uuid,
    owner: Uuid,
    at: DateTime<Utc>,
) -> Result<bool, WriteError> {
    // Armed pool transactions read committed, so the probe sees a spawn that won the dispatch lock.
    pool.fenced_transaction(None, async |tx| {
        let claimed = tx
            .query_opt(
                "SELECT 1 FROM tasks
                 WHERE id = $1 AND claimed_by_session_id = $2 AND closed_at IS NULL
                   AND escalated_at IS NULL AND is_escalated IS NOT TRUE FOR NO KEY UPDATE",
                &[&task_id, &owner],
            )
            .await?
            .is_some();
        if !claimed {
            return Ok(false);
        }
        tx.acquire_lock(&SessionVariableTransfer::new([owner])).await?;
        if let Some(session) = tx
            .query_opt(
                "SELECT status, agent_depth FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
                &[&owner],
            )
            .await?
        {
            let status: Option<&str> = column(&session, 0)?;
            let depth: Option<i32> = column(&session, 1)?;
            if pipeline_session_is_live(status, depth.unwrap_or_default()) {
                return Ok(false);
            }
        }
        tx.acquire_lock(&DispatchMutexRow { task_id }).await?;
        let active_run = tx
            .query_opt(
                "SELECT 1 FROM agent_runs WHERE task_id = $1 AND status IN ('pending', 'running') LIMIT 1",
                &[&task_id],
            )
            .await?
            .is_some();
        if active_run {
            return Ok(false);
        }
        let run_id = Uuid::new_v4();
        let holder = format!("pipeline_heartbeat:{run_id}");
        if acquire_dispatch_lease_in(
            tx,
            &DispatchLease {
                task_id,
                holder: &holder,
                action_kind: "stale_task_recovery",
                run_id,
                now: at,
                ttl: TimeDelta::seconds(30),
            },
        )
        .await?
        .is_err()
        {
            return Ok(false);
        }
        release_locked(tx, &task_id.to_string(), Some(owner)).await?;
        clear_dispatch_mutex_by_run_in(tx, run_id).await?;
        Ok(true)
    })
    .await
}
