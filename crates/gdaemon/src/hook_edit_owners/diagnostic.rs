//! Bounded logging for the outcome of edit attribution.

use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

use gobby_workflows::event::HookEvent;
use gobby_workflows::normalize::is_shell_tool;
use serde_json::Value;
use uuid::Uuid;

use super::ledger;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CreditReason {
    NotCompleted,
    Credited,
    NoEligibleEdit,
    Conflict,
    ProofUnavailable,
    PersistenceFailed,
}

impl CreditReason {
    pub(super) fn no_credit(unavailable: bool) -> Self {
        if unavailable {
            Self::ProofUnavailable
        } else {
            Self::NoEligibleEdit
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CreditRejection {
    #[error(transparent)]
    Proof(anyhow::Error),
    #[error("{0}")]
    Refused(String),
}

pub(super) fn emit(
    session: Uuid,
    event: &HookEvent,
    completion_status: &str,
    reason: CreditReason,
) {
    if !tracing::enabled!(target: "gobby", tracing::Level::INFO) {
        return;
    }
    let tool_name = event
        .data
        .get("_original_tool_name")
        .and_then(Value::as_str)
        .filter(|name| ledger::is_named_edit(name))
        .unwrap_or_else(|| ledger::tool_name(event));
    let tool_name = if ledger::is_named_edit(tool_name) || is_shell_tool(tool_name) {
        tool_name
    } else {
        "unknown"
    };
    // Join observations of the same call within this daemon without emitting the provider ID.
    static CALL_CORRELATION: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let call_correlation = event
        .lifecycle
        .request_id
        .as_deref()
        .map(|id| CALL_CORRELATION.hash_one((session, id)));
    tracing::info!(
        target: "gobby",
        hook_type = ?event.event_type,
        tool_name,
        call_correlation = ?call_correlation,
        completion_status,
        credited = reason == CreditReason::Credited,
        credit_reason = ?reason,
        "edit attribution"
    );
}
