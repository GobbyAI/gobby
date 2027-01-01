//! Dormant reader and checked effects for an exact shared Codex seat.

use chrono::{DateTime, Utc};
use gobby_core::{postgres_pool::Transaction, session_variables::SessionVariableMutation};
use gobby_ingress::sessions::seat_search::Seat;
use gobby_sessions::{model::TERMINAL_OWNER_STATUSES, mutate::update_status_in};
use gobby_terminals::{
    native_seat::{ProbeError, SEAT_KEYS, recorded_cli},
    repository::mark_exited_in,
};
use serde_json::Value;
use uuid::Uuid;

use super::{Monitor, TerminalProbe};

pub(crate) mod binding;
#[cfg(test)]
mod events;
#[cfg(test)]
mod observer;
#[cfg(test)]
pub(super) mod sweep;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexThreadSeatRead {
    Observe,
    Interrupt,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexThreadSeatLookup {
    ProvenUnbound,
    Unknown,
    Bound(Box<CodexThreadSeatSnapshot>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexConnectionGeneration(pub(crate) Uuid);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CodexWorkerEvidence {
    Live {
        process: Seat,
        generation: CodexConnectionGeneration,
    },
    ProvenDead {
        process: Seat,
    },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexThreadState {
    Idle,
    Active {
        turn_id: Option<String>,
        waiting_on_approval: bool,
        waiting_on_user_input: bool,
    },
    NotLoaded,
    SystemError,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexThreadSeatSnapshot {
    pub(crate) machine_id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) terminal_id: Uuid,
    pub(crate) terminal_epoch: String,
    pub(crate) row_updated_at: DateTime<Utc>,
    pub(crate) terminal_updated_at: DateTime<Utc>,
    pub(crate) tui: Seat,
    pub(crate) thread_id: String,
    pub(crate) worker: CodexWorkerEvidence,
    pub(crate) state: CodexThreadState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexThreadAction {
    ContinueCompact,
    Interrupt,
    Wake,
}

enum BindingEvidence {
    ProvenUnbound,
    Unknown,
    Bound(Box<CodexThreadSeatSnapshot>),
}

pub(crate) struct ProviderRead {
    pub(crate) generation: CodexConnectionGeneration,
    pub(crate) thread_id: String,
    pub(crate) ephemeral: Option<bool>,
    pub(crate) state: CodexThreadState,
}

fn lookup(
    binding: BindingEvidence,
    provider_read: Option<ProviderRead>,
    _purpose: CodexThreadSeatRead,
) -> CodexThreadSeatLookup {
    let mut snapshot = match binding {
        BindingEvidence::ProvenUnbound => return CodexThreadSeatLookup::ProvenUnbound,
        BindingEvidence::Unknown => return CodexThreadSeatLookup::Unknown,
        BindingEvidence::Bound(snapshot) => snapshot,
    };
    snapshot.state = match (snapshot.worker, provider_read) {
        (CodexWorkerEvidence::ProvenDead { .. }, _) => CodexThreadState::Unknown,
        (
            CodexWorkerEvidence::Live { generation, .. },
            Some(ProviderRead {
                generation: read_generation,
                thread_id,
                ephemeral: Some(false),
                state,
            }),
        ) if generation == read_generation && snapshot.thread_id == thread_id => state,
        _ => return CodexThreadSeatLookup::Unknown,
    };
    CodexThreadSeatLookup::Bound(snapshot)
}

fn permits_action(
    captured: &CodexThreadSeatSnapshot,
    current: &CodexThreadSeatLookup,
    action: CodexThreadAction,
) -> bool {
    let CodexThreadSeatLookup::Bound(current) = current else {
        return false;
    };
    if captured != current.as_ref() || !matches!(current.worker, CodexWorkerEvidence::Live { .. }) {
        return false;
    }
    match (action, &current.state) {
        (CodexThreadAction::ContinueCompact | CodexThreadAction::Wake, CodexThreadState::Idle) => {
            true
        }
        (
            CodexThreadAction::Interrupt,
            CodexThreadState::Active {
                turn_id: Some(id), ..
            },
        ) => !id.is_empty(),
        _ => false,
    }
}

/// Settle a lost seat using the process birth result gathered for `seat.tui.pid`.
pub(super) async fn settle_lost_tui(
    monitor: &Monitor,
    seat: &CodexThreadSeatSnapshot,
    tui_birth: Result<f64, ProbeError>,
) -> anyhow::Result<bool> {
    let gone = match tui_birth {
        Err(ProbeError::Gone) => true,
        Ok(birth) => {
            birth.is_finite() && birth > 0.0 && (birth - seat.tui.create_time).abs() >= 1.0
        }
        Err(ProbeError::Unreadable) => false,
    };
    if !gone || seat.machine_id != monitor.machine_id {
        return Ok(false);
    }
    let registration = monitor
        .processor
        .as_ref()
        .and_then(|processor| processor.registration_snapshot(seat.session_id));
    let variables = SessionVariableMutation {
        session_id: seat.session_id,
    };
    let expired = monitor
        .pool
        .transaction(Some(&variables), async |tx| -> anyhow::Result<_> {
            if !lock_current_seat(tx, seat).await? || !mark_exited_in(tx, seat.terminal_id).await? {
                return Ok(None);
            }
            let row = update_status_in(
                tx,
                seat.session_id,
                "expired",
                None,
                monitor.status_sink.clone(),
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("locked Codex session disappeared"))?;
            Ok(Some(row))
        })
        .await?;
    let Some(row) = expired else {
        return Ok(false);
    };
    // The transaction already settled the exact terminal.
    monitor
        .clean_up(&row, TerminalProbe::Unavailable, registration.as_ref())
        .await;
    Ok(true)
}

/// Release the pane after a verified not-loaded read while the recorded TUI lives.
pub(super) async fn release_not_loaded(
    monitor: &Monitor,
    seat: &CodexThreadSeatSnapshot,
    tui_birth: Result<f64, ProbeError>,
) -> anyhow::Result<bool> {
    let CodexWorkerEvidence::Live { process, .. } = seat.worker else {
        return Ok(false);
    };
    let Ok(worker_pid) = i32::try_from(process.pid) else {
        return Ok(false);
    };
    if seat.machine_id != monitor.machine_id
        || seat.state != CodexThreadState::NotLoaded
        || !matches!(tui_birth, Ok(birth) if (birth - seat.tui.create_time).abs() < 1.0)
    {
        return Ok(false);
    }
    let machine = seat.machine_id.to_string();
    monitor
        .pool
        .transaction(None, async |tx| -> anyhow::Result<bool> {
            if !lock_current_seat(tx, seat).await? {
                return Ok(false);
            }
            if tx
                .query_opt(
                    "SELECT 1 FROM codex_thread_hosts
                     WHERE machine_id = $1 AND external_id = $2
                       AND host_pid = $3 AND host_create_time = $4
                     FOR SHARE",
                    &[&machine, &seat.thread_id, &worker_pid, &process.create_time],
                )
                .await?
                .is_none()
            {
                return Ok(false);
            }
            tx.execute(
                "UPDATE terminals SET session_id = NULL, updated_at = now() WHERE id = $1",
                &[&seat.terminal_id],
            )
            .await?;
            tx.execute(
                "UPDATE sessions SET terminal_context = terminal_context - $2::text[],
                                     updated_at = now() WHERE id = $1",
                &[&seat.session_id, &&SEAT_KEYS[..]],
            )
            .await?;
            Ok(true)
        })
        .await
}

// Binding and release take session then terminal row locks. The monitor's armed
// pool checks the deployment fence before either lock.
async fn lock_current_seat(
    tx: &Transaction<'_>,
    seat: &CodexThreadSeatSnapshot,
) -> anyhow::Result<bool> {
    if seat.terminal_epoch.is_empty() || seat.tui.pid == 0 || !seat.tui.create_time.is_finite() {
        return Ok(false);
    }
    let terminal = seat.terminal_id.to_string();
    let Some(session) = tx
        .query_opt(
            "SELECT project_id, terminal_context FROM sessions s
             WHERE id = $1 AND machine_id = $2 AND updated_at = $3
               AND source = 'codex' AND session_type = 'terminal' AND external_id = $4
               AND status = ANY($5::text[])
               AND terminal_context->>'gobby_terminal_id' = $6
               AND terminal_context->>'gobby_host_epoch' = $7
               AND NOT EXISTS (
                   SELECT 1 FROM agent_runs r
                   WHERE r.id = s.agent_run_id AND r.status IN ('pending', 'running')
               )
             FOR NO KEY UPDATE",
            &[
                &seat.session_id,
                &seat.machine_id,
                &seat.row_updated_at,
                &seat.thread_id,
                &&TERMINAL_OWNER_STATUSES[..],
                &terminal,
                &seat.terminal_epoch,
            ],
        )
        .await?
    else {
        return Ok(false);
    };
    let project_id: Uuid = session.try_get("project_id")?;
    let context: Value = session.try_get("terminal_context")?;
    if context.as_object().and_then(recorded_cli) != Some((seat.tui.pid, seat.tui.create_time)) {
        return Ok(false);
    }
    Ok(tx
        .query_opt(
            "SELECT id FROM terminals
             WHERE id = $1 AND session_id = $2 AND machine_id = $3 AND project_id = $4
               AND host_epoch = $5 AND updated_at = $6 AND backend = 'native'
               AND state = 'live' AND ownership = 'gobby' AND agent_run_id IS NULL
             FOR UPDATE",
            &[
                &seat.terminal_id,
                &seat.session_id,
                &seat.machine_id,
                &project_id,
                &seat.terminal_epoch,
                &seat.terminal_updated_at,
            ],
        )
        .await?
        .is_some())
}

#[cfg(test)]
#[path = "codex_shared/tests.rs"]
mod tests;
