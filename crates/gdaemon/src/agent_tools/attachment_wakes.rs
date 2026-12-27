use std::sync::Arc;
use std::time::Duration;

use gobby_agents::messaging::mailbox::{Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{MIN_WRITE_BUDGET, NoticeWakeOp, OpError, WorkerOps};

pub(super) struct WorkerWake<C = WorkerLink> {
    pub(super) pool: Arc<Pool>,
    #[cfg(unix)]
    pub(super) worker_ops: WorkerOps<C>,
    #[cfg(not(unix))]
    pub(super) worker_ops: std::marker::PhantomData<C>,
    #[cfg(unix)]
    pub(super) notice: bool,
}

impl<C: WorkerChannel + Send + Sync + 'static> WakeDispatcher for WorkerWake<C> {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        // One lease for the whole dispatch: the wake below is refused once this one was lost.
        Box::pin(self.pool.effective_capture().scope(async move {
            let recipients: Vec<_> = messages.iter().map(|message| message.to_session).collect();
            let rows = self
                .pool
                .get()
                .await
                .map_err(DomainError::internal)?
                .query(
                    "SELECT id, status FROM sessions WHERE id = ANY($1)",
                    &[&recipients],
                )
                .await
                .map_err(DomainError::internal)?;
            let mut states = std::collections::HashMap::with_capacity(rows.len());
            for row in rows {
                states.insert(
                    row.try_get::<_, uuid::Uuid>(0)
                        .map_err(DomainError::internal)?,
                    row.try_get::<_, String>(1).map_err(DomainError::internal)?,
                );
            }
            let live: Vec<_> = recipients
                .iter()
                .copied()
                .filter(|id| {
                    states
                        .get(id)
                        .is_some_and(|status| LIVE_SESSION_STATUSES.contains(&status.as_str()))
                })
                .collect();
            let mut outcomes = match self.dispatch_live(&live).await {
                Ok(outcomes) => outcomes.into_iter(),
                Err(reason) => live
                    .iter()
                    .map(|session| json!({"session_id": session, "delivered": false, "error_code": reason, "decline_reason": reason}))
                    .collect::<Vec<_>>()
                    .into_iter(),
            };
            Ok(messages.iter().map(|message| {
                let status = states.get(&message.to_session).map(String::as_str);
                let details = match status {
                    Some(status) if LIVE_SESSION_STATUSES.contains(&status) => {
                        outcomes.next().unwrap_or_else(|| json!({"error_code": "wake_dispatch_failed"}))
                    }
                    _ => {
                        let code = if status == Some("expired") { "session_expired" } else { "session_not_live" };
                        json!({"session_status": status, "method": null, "skipped": code, "error_code": code, "decline_reason": code})
                    }
                };
                WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: details["delivered"] == true,
                    details,
                }
            }).collect())
        }))
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerWake<C> {
    async fn dispatch_live(&self, recipients: &[uuid::Uuid]) -> Result<Vec<Value>, &'static str> {
        if recipients.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(unix)]
        {
            let ops = if self.notice {
                self.worker_ops.clone()
            } else {
                self.worker_ops.under_lease(&self.pool)
            };
            dispatch_live_wakes(&ops, recipients, self.notice).await
        }
        #[cfg(not(unix))]
        Err("wake_dispatch_unavailable")
    }
}

/// Asks the worker behind `worker_ops` to wake `recipients`, then polls for one outcome each, in
/// order. An error names why no outcome is known; the worker may still have sent the wake.
pub(crate) async fn dispatch_live_wakes<C: WorkerChannel + Send + 'static>(
    worker_ops: &WorkerOps<C>,
    recipients: &[uuid::Uuid],
    notice: bool,
) -> Result<Vec<Value>, &'static str> {
    const RPC_BUDGET: Duration = Duration::from_secs(1);
    const COMPLETION_BUDGET: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(200);
    const UNKNOWN: &str = "wake_completion_unknown";

    let client = worker_ops.current().ok_or("wake_dispatch_unavailable")?;
    let start = Instant::now();
    let params = json!({"session_ids": recipients});
    let deadline = start + RPC_BUDGET;
    let submission = if notice {
        client
            .invoke_notice_wake(NoticeWakeOp::Submit, params, deadline)
            .await
    } else {
        client
            .invoke_bounded("submit_live_wakes", params, deadline)
            .await
    };
    let result = submission.map_err(|error| match error {
        OpError::Unwritten | OpError::NotServing | OpError::UnknownCommand => {
            "wake_dispatch_unavailable"
        }
        OpError::OpFailed(_) if notice => "wake_dispatch_failed",
        _ => UNKNOWN,
    })?;
    let job_id = match serde_json::from_value::<WakeSubmission>(result).map_err(|_| UNKNOWN)? {
        WakeSubmission::Submitted { job_id } => job_id,
        WakeSubmission::Capacity => return Err("wake_dispatch_capacity"),
    };
    // The dispatcher runs on the Python owner loop outside the exchange. A ticket
    // belongs to that generation, so a lost reply or generation change ends polling.
    let deadline = start + COMPLETION_BUDGET;
    loop {
        if worker_ops.current().map(|current| current.generation()) != Some(client.generation()) {
            return Err(UNKNOWN);
        }
        let now = Instant::now();
        if deadline.saturating_duration_since(now) < MIN_WRITE_BUDGET {
            return Err("wake_completion_pending");
        }
        let params = json!({"job_id": job_id});
        let poll_deadline = (now + RPC_BUDGET).min(deadline);
        let reply = if notice {
            client
                .invoke_notice_wake(NoticeWakeOp::Poll, params, poll_deadline)
                .await
        } else {
            client
                .poll_bounded("poll_live_wakes", params, poll_deadline)
                .await
        }
        .map_err(|error| match error {
            OpError::OpFailed(_) if notice => "wake_dispatch_failed",
            _ => UNKNOWN,
        })?;
        match serde_json::from_value::<WakePoll>(reply).map_err(|_| UNKNOWN)? {
            WakePoll::Pending => {
                tokio::time::sleep_until((now + POLL_INTERVAL).min(deadline)).await;
            }
            WakePoll::Complete { outcomes } if outcomes_match(&outcomes, recipients) => {
                return Ok(outcomes);
            }
            _ => return Err(UNKNOWN),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum WakeSubmission {
    Submitted { job_id: uuid::Uuid },
    Capacity,
}

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum WakePoll {
    Pending,
    Unknown,
    Complete { outcomes: Vec<Value> },
}

fn outcomes_match(outcomes: &[Value], recipients: &[uuid::Uuid]) -> bool {
    outcomes.len() == recipients.len()
        && outcomes.iter().zip(recipients).all(|(outcome, recipient)| {
            outcome["delivered"].is_boolean()
                && outcome["session_id"]
                    .as_str()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    == Some(*recipient)
        })
}

#[cfg(all(test, unix))]
mod lost_lease_tests;
