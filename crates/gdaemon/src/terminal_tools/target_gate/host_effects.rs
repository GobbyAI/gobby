//! Owner-mode tool effects against the terminal's recorded host slot.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::HOST_DEADLINE;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::process_identity::group::{GroupState, recorded_group};
use gobby_terminals::control::{ControlError, Snapshot};
use gobby_terminals::repository::{self, RepositoryError, State, Terminal};
use serde_json::json;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::{NativeTargetGate, same_binding};
use crate::lifecycle::worker_ops::OpError;
use crate::run_terminal::{
    GtermRunHost, RunHost, RunHostControl, SNAPSHOT_MAX_BYTES, SNAPSHOT_MAX_LINES, recorded_slot,
    settled_snapshot, wait_for_host_absence,
};
use crate::session_terminals::SlotIdentity;

const KILL_GRACE_MS: u64 = 1000;
const STOP_DEADLINE: Duration = Duration::from_secs(10);

impl NativeTargetGate {
    async fn listed_host(
        &self,
        row: &Terminal,
        end: Instant,
    ) -> Option<(GtermRunHost, Box<dyn RunHostControl>, SlotIdentity)> {
        let slot = recorded_slot(row)?;
        let home = self.home.get()?;
        let machine = read_machine_id_from_home(home).ok()?;
        if Uuid::parse_str(&machine).ok()? != row.machine_id {
            return None;
        }
        let host = GtermRunHost::new(Arc::clone(&self.pool), home.clone(), row.machine_id);
        let mut control = timeout_at(end, host.open()).await.ok()?.ok()?;
        let inventory = timeout_at(end, control.list()).await.ok()?.ok()?;
        slot.listed_by(&inventory).then_some((host, control, slot))
    }

    async fn read_host_target(&self, id: Uuid, end: Instant) -> Result<Option<Terminal>, OpError> {
        self.pool
            .transaction_until(end, None, async |tx| -> Result<_, RepositoryError> {
                repository::get(tx, id).await
            })
            .await
            .map_err(|_| OpError::NotServing)
    }

    pub(crate) async fn capture_from_host(
        &self,
        id: Uuid,
        expected: Option<&Terminal>,
        lines: i64,
    ) -> Result<Option<Snapshot>, OpError> {
        let end = Instant::now() + HOST_DEADLINE;
        let lease = self.pool.effective_capture();
        lease
            .clone()
            .scope(async {
                let Some(row) = self.read_host_target(id, end).await? else {
                    return Ok(None);
                };
                if expected.is_some_and(|expected| !same_host_binding(expected, &row))
                    || !matches!(row.state, State::Live | State::Orphaned)
                {
                    return Ok(None);
                }
                let Some((_, mut control, slot)) = self.listed_host(&row, end).await else {
                    return Ok(None);
                };
                if !lease.is_current() {
                    return Err(OpError::NotServing);
                }
                let lines = usize::try_from(lines).unwrap_or(0).min(SNAPSHOT_MAX_LINES);
                let snapshot = match timeout_at(
                    end,
                    settled_snapshot(control.as_mut(), &slot.slot, SNAPSHOT_MAX_BYTES, lines),
                )
                .await
                {
                    Ok(Ok(snapshot)) => snapshot,
                    Ok(Err(ControlError::Host { error, .. }))
                        if matches!(error.as_str(), "not_found" | "terminal_gone") =>
                    {
                        return Ok(None);
                    }
                    _ => {
                        return Err(OpError::OpFailed(
                            "Terminal snapshot unavailable".to_owned(),
                        ));
                    }
                };
                // Discard a reply that raced a rebind or a daemon lease change.
                let current = self.read_host_target(id, end).await?;
                Ok((lease.is_current()
                    && current.is_some_and(|current| same_host_binding(&row, &current)))
                .then_some(snapshot))
            })
            .await
    }

    pub(crate) async fn terminate_on_host(&self, expected: &Terminal) -> Result<bool, OpError> {
        let now = Instant::now();
        let end = now + STOP_DEADLINE;
        let lease = self.pool.effective_capture();
        lease
            .clone()
            .scope(async {
                let Some((host, mut control, slot)) =
                    self.listed_host(expected, now + HOST_DEADLINE).await
                else {
                    return Err(unproven_stop());
                };
                let Some(host_pid) = host.pid().filter(|pid| i64::from(*pid) != slot.pgid) else {
                    return Err(unproven_stop());
                };
                let current = self.read_host_target(expected.id, end).await?;
                if !lease.is_current()
                    || !current.is_some_and(|current| same_host_binding(expected, &current))
                {
                    return Err(unproven_stop());
                }
                // The control request names the already-proven slot of this host connection.
                // Prove removal and group exit before starting the settlement transaction.
                if !matches!(
                    timeout_at(end, control.kill_reporting(&slot.slot, KILL_GRACE_MS)).await,
                    Ok(Ok(true))
                ) || !wait_for_host_absence(control.as_mut(), &slot, end, || {
                    recorded_group(
                        slot.pgid,
                        &|start| slot.born.matches(&json!(start)),
                        &[host_pid],
                    ) == GroupState::Dead
                })
                .await
                    || !lease.is_current()
                {
                    return Err(unproven_stop());
                }
                self.pool
                    .transaction_until(end, None, async |tx| -> Result<_, RepositoryError> {
                        let Some(mut row) = repository::get_for_update(tx, expected.id).await?
                        else {
                            return Ok(false);
                        };
                        let already_exited = row.state == State::Exited;
                        if already_exited {
                            // The normal exit event may have settled this exact attempt first.
                            row.state = expected.state;
                        }
                        if !same_host_binding(expected, &row) {
                            return Ok(false);
                        }
                        if already_exited {
                            return Ok(true);
                        }
                        repository::mark_exited_in(tx, row.id).await
                    })
                    .await
                    .map_err(|_| unproven_stop())
            })
            .await
    }
}

fn same_host_binding(before: &Terminal, after: &Terminal) -> bool {
    same_binding(before, after)
        && before.agent_run_id == after.agent_run_id
        && before.ownership == after.ownership
}

fn unproven_stop() -> OpError {
    OpError::OpFailed("Terminal stop could not be confirmed".to_owned())
}
