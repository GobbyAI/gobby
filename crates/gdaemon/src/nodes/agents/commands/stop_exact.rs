//! Stop evidence for one node-local run and terminal pair.

use std::sync::atomic::{AtomicBool, Ordering};

use gobby_terminals::control::Inventory;

use super::{
    Admitted, Arc, CANCEL_GRACE_MS, CancelSignal, ControlError, Dispatched, KillSignal, NodeAgents,
    PoisonError, Stage, StopExactPayload, now_ms, reply_err,
};
use crate::node_commands::{StopExactResult, StopExactStatus};

pub(super) async fn admit(
    agents: &Arc<NodeAgents>,
    request_id: String,
    payload: StopExactPayload,
) -> Admitted {
    let mut state = agents.state.lock().await;
    let turn = agents.lanes.enter(&payload.run_id);
    let superseded = state
        .runs
        .get(&payload.run_id)
        .is_some_and(|run| run.terminal_id != payload.terminal_id);
    if !superseded {
        let mut next = state.clone();
        next.cancelled.insert(payload.run_id.clone(), now_ms());
        if let Err(error) = next.commit(&agents.home, &agents.changed) {
            let reply = reply_err(
                &request_id,
                "command_failed",
                format!("record exact stop: {error:#}"),
                Stage::None,
            );
            return Admitted::Answered(Dispatched::held(reply, turn));
        }
        *state = next;
    }
    Admitted::StopExact {
        agents: Arc::clone(agents),
        request_id,
        payload,
        superseded,
        turn,
    }
}

pub(super) async fn run(
    agents: &NodeAgents,
    payload: StopExactPayload,
    superseded: bool,
) -> StopExactResult {
    use StopExactStatus::{Absent, Stopped, Unproven};

    if !superseded {
        let preparation = {
            let preparing = agents
                .preparing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            preparing.get(&payload.run_id).map(|entry| {
                entry.cancel.send_replace(true);
                Arc::clone(&entry.busy)
            })
        };
        if let Some(busy) = preparation {
            drop(busy.lock().await);
        }
    }

    // HostControl may reconnect after an I/O failure. Only reads may be repeated once the
    // outcome of a kill could be ambiguous.
    let kill_started = Arc::new(AtomicBool::new(false));
    let payload = Arc::new(payload);
    let result = agents
        .host
        .call(|client| {
            let payload = Arc::clone(&payload);
            let kill_started = Arc::clone(&kill_started);
            Box::pin(async move {
                if kill_started.load(Ordering::Relaxed) {
                    return Ok(evidence(Unproven, client.host_epoch().map(str::to_owned)));
                }
                let inventory = client.list().await?;
                let epoch = Some(inventory.epoch.clone());
                if inventory.epoch.is_empty() || epoch != payload.expected_host_epoch {
                    return Ok(evidence(Unproven, epoch));
                }
                let handle = match exact_handle(&inventory, &payload) {
                    Ok(Some(handle)) => handle,
                    Ok(None) if !superseded => return Ok(evidence(Absent, epoch)),
                    Ok(None) | Err(()) => return Ok(evidence(Unproven, epoch)),
                };
                let signal = match payload.signal {
                    CancelSignal::Term => KillSignal::Term,
                    CancelSignal::Kill => KillSignal::Kill,
                };
                kill_started.store(true, Ordering::Relaxed);
                let killed = client
                    .kill_reporting_with_signal(handle, CANCEL_GRACE_MS, signal)
                    .await?;
                let fresh = client.list().await?;
                let status = if killed
                    && fresh.epoch == inventory.epoch
                    && exact_handle(&fresh, &payload) == Ok(None)
                {
                    Stopped
                } else {
                    Unproven
                };
                Ok(evidence(status, Some(fresh.epoch)))
            })
        })
        .await;
    match result {
        Ok(result) => result,
        Err(ControlError::EpochChanged { actual, .. }) => evidence(Unproven, Some(actual)),
        Err(_) => evidence(Unproven, None),
    }
}

fn evidence(status: StopExactStatus, observed_host_epoch: Option<String>) -> StopExactResult {
    StopExactResult {
        status,
        observed_host_epoch,
    }
}

/// Reject incomplete identities and handles that could refer to another inventory entry.
fn exact_handle<'a>(
    inventory: &'a Inventory,
    payload: &StopExactPayload,
) -> Result<Option<&'a str>, ()> {
    let mut matched = None;
    for slot in &inventory.terminals {
        let terminal_id = slot["terminal_id"].as_str().ok_or(())?;
        let spawn_key = slot["spawn_key"].as_str().ok_or(())?;
        if terminal_id == payload.terminal_id && spawn_key == payload.run_id {
            let handle = slot["host_terminal_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(())?;
            if matched.replace(handle).is_some() {
                return Err(());
            }
        }
    }
    if let Some(handle) = matched
        && inventory
            .terminals
            .iter()
            .filter(|slot| slot["host_terminal_id"] == handle)
            .count()
            != 1
    {
        return Err(());
    }
    Ok(matched)
}
