//! Wait for an enrolled node to appear on its authenticated hub connection.

use std::error::Error;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;
use tokio::time::{Instant, sleep_until, timeout_at};
use uuid::Uuid;

/// The parts of the authenticated `/api/machines` reply needed by install.
#[derive(Debug, Deserialize)]
pub struct MachineList {
    machines: Vec<MachineStatus>,
}

#[derive(Debug, Deserialize)]
pub struct MachineStatus {
    pub id: Uuid,
    pub hostname: Option<String>,
    pub node_version: Option<String>,
    connected: bool,
    refusal: Option<MachineRefusal>,
    target_release: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MachineRefusal {
    message: String,
}

/// Both connection deadlines are measured from the start of the wait.
#[derive(Clone, Copy, Debug)]
pub struct WaitPolicy {
    pub poll_interval: Duration,
    pub connect_timeout: Duration,
    pub converge_timeout: Duration,
}

#[derive(Debug, Error)]
pub enum WaitError<E: Error + 'static> {
    #[error("invalid node connection wait timing")]
    InvalidTiming,
    #[error("could not read the hub's machine status")]
    Poll(#[source] E),
    #[error("hub refused the node: {message}")]
    Refused { message: String },
    #[error("node did not connect before the deadline")]
    TimedOut { last_refusal: Option<String> },
}

/// Wait for this node's machine ID, using a caller-supplied authenticated poll.
/// The caller owns transport admission and decides which poll failures are fatal.
/// The first refusal with a target extends the deadline and announces the move once.
pub async fn wait_for_connection<E: Error + 'static>(
    machine_id: Uuid,
    policy: WaitPolicy,
    mut poll: impl AsyncFnMut() -> Result<MachineList, E>,
    mut moving_to: impl FnMut(&str),
) -> Result<MachineStatus, WaitError<E>> {
    if policy.poll_interval.is_zero()
        || policy.connect_timeout.is_zero()
        || policy.converge_timeout < policy.connect_timeout
    {
        return Err(WaitError::InvalidTiming);
    }
    let started = Instant::now();
    let mut deadline = started
        .checked_add(policy.connect_timeout)
        .ok_or(WaitError::InvalidTiming)?;
    let convergence_deadline = started
        .checked_add(policy.converge_timeout)
        .ok_or(WaitError::InvalidTiming)?;
    let mut moving = false;
    let mut last_refusal = None;
    while Instant::now() < deadline {
        let Ok(report) = timeout_at(deadline, poll()).await else {
            break;
        };
        let report = report.map_err(WaitError::Poll)?;
        if let Some(row) = report.machines.into_iter().find(|row| row.id == machine_id) {
            if row.connected {
                return Ok(row);
            }
            if let Some(refusal) = row.refusal {
                let Some(target) = row.target_release.filter(|target| !target.is_empty()) else {
                    return Err(WaitError::Refused {
                        message: refusal.message,
                    });
                };
                last_refusal = Some(refusal.message);
                if !moving {
                    moving = true;
                    deadline = convergence_deadline;
                    moving_to(&target);
                }
            }
        }
        let now = Instant::now();
        let delay = policy
            .poll_interval
            .min(deadline.saturating_duration_since(now));
        sleep_until(now + delay).await;
    }
    Err(WaitError::TimedOut { last_refusal })
}

#[cfg(test)]
mod tests;
