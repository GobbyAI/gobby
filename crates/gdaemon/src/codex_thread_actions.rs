//! Reconciliation of a stored wake on one checked Codex thread.

#![allow(
    dead_code,
    reason = "Dormant until the checked P4 adapter is connected"
)]

use std::collections::HashSet;
use std::future::Future;

use gobby_agents::messaging::wake::WAKE_PROMPT;
use gobby_core::acp::codex::{CodexThreadActionError, QueuePage, RecentTurn};

#[cfg(test)]
mod reconciliation_tests;

/// The caller binds these operations to the recorded thread and sets one action deadline.
/// The adapter rechecks the seat incarnation, root, and connection before every call.
pub(crate) trait CheckedWakeRecovery {
    fn queue_page(
        &mut self,
        cursor: Option<&str>,
    ) -> impl Future<Output = Result<QueuePage, CodexThreadActionError>> + Send;

    fn recent_turns(
        &mut self,
    ) -> impl Future<Output = Result<Vec<RecentTurn>, CodexThreadActionError>> + Send;

    fn remove(
        &mut self,
        submission_id: &str,
    ) -> impl Future<Output = Result<bool, CodexThreadActionError>> + Send;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reconciliation {
    Removed,
    Delivered,
    Absent,
    /// Keep the record and hold the thread. A later wake must reconcile it first.
    Indeterminate,
}

pub(crate) enum PriorAdd {
    /// The add gave its final answer, or its sender is proven dead and its request cannot
    /// still reach Codex. A new passive connection generation does not establish this.
    Ended,
    /// The earlier request may still reach Codex. Only positive evidence can settle it.
    MayStillArrive,
}

enum QueueScan {
    Exact(String),
    MissingOnSinglePage,
    MissingAcrossPages,
}

/// Settle the exact record before considering another add. An invalid or lost add reply
/// calls for the same evidence: a queue scan and a full recent history read.
pub(crate) async fn reconcile_wake(
    port: &mut impl CheckedWakeRecovery,
    message_id: &str,
    prior_add: PriorAdd,
) -> Reconciliation {
    let Ok(queued) = find_queued_wake(port, message_id).await else {
        return Reconciliation::Indeterminate;
    };
    let Ok(delivered) = in_turn_history(port, message_id).await else {
        return Reconciliation::Indeterminate;
    };
    match (queued, delivered) {
        (QueueScan::MissingOnSinglePage | QueueScan::MissingAcrossPages, true) => {
            Reconciliation::Delivered
        }
        (QueueScan::MissingOnSinglePage, false) if matches!(prior_add, PriorAdd::Ended) => {
            Reconciliation::Absent
        }
        (QueueScan::MissingOnSinglePage | QueueScan::MissingAcrossPages, false) => {
            Reconciliation::Indeterminate
        }
        (QueueScan::Exact(submission_id), delivered) => match port.remove(&submission_id).await {
            Ok(true) if delivered => Reconciliation::Delivered,
            Ok(true) => Reconciliation::Removed,
            Ok(false)
                if delivered || matches!(in_turn_history(port, message_id).await, Ok(true)) =>
            {
                Reconciliation::Delivered
            }
            Ok(false) | Err(_) => Reconciliation::Indeterminate,
        },
    }
}

async fn find_queued_wake(
    port: &mut impl CheckedWakeRecovery,
    message_id: &str,
) -> Result<QueueScan, CodexThreadActionError> {
    let mut found = None;
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let page = port.queue_page(cursor.as_deref()).await?;
        for submission in page.data {
            if submission.client_user_message_id != message_id {
                continue;
            }
            if found.is_some() || !submission.is_exact_text(WAKE_PROMPT) {
                return Err(CodexThreadActionError::InvalidReply);
            }
            found = Some(submission.id);
        }
        let Some(next) = page.next_cursor else {
            return Ok(match found {
                Some(id) => QueueScan::Exact(id),
                None if cursor.is_none() => QueueScan::MissingOnSinglePage,
                // Codex's offset cursor can skip an entry that moves onto an earlier page.
                None => QueueScan::MissingAcrossPages,
            });
        };
        if !seen.insert(next.clone()) {
            return Err(CodexThreadActionError::InvalidReply);
        }
        cursor = Some(next);
    }
}

async fn in_turn_history(
    port: &mut impl CheckedWakeRecovery,
    message_id: &str,
) -> Result<bool, CodexThreadActionError> {
    Ok(port
        .recent_turns()
        .await?
        .iter()
        .any(|turn| turn.has_client_user_message(message_id)))
}
