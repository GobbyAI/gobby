//! Tests-first interface for an exact shared Codex seat.

use chrono::{DateTime, Utc};
use gobby_ingress::sessions::seat_search::Seat;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexThreadSeatRead {
    Observe,
    Interrupt,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexThreadSeatLookup {
    ProvenUnbound,
    Unknown,
    Bound(CodexThreadSeatSnapshot),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexConnectionGeneration(pub(super) Uuid);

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
    Bound(CodexThreadSeatSnapshot),
}

struct ProviderRead {
    generation: CodexConnectionGeneration,
    thread_id: String,
    ephemeral: Option<bool>,
    state: CodexThreadState,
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
    _captured: &CodexThreadSeatSnapshot,
    _current: &CodexThreadSeatLookup,
    _action: CodexThreadAction,
) -> bool {
    false
}

pub(super) async fn settle_lost_tui(
    _monitor: &super::Monitor,
    _seat: &CodexThreadSeatSnapshot,
) -> anyhow::Result<bool> {
    std::future::ready(Ok(false)).await
}

pub(super) async fn release_not_loaded(
    _monitor: &super::Monitor,
    _seat: &CodexThreadSeatSnapshot,
) -> anyhow::Result<bool> {
    std::future::ready(Ok(false)).await
}

#[path = "codex_shared/tests.rs"]
mod tests;
