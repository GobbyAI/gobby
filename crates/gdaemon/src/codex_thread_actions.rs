//! Dormant wake delivery and reconciliation on a checked Codex thread.

#![allow(
    dead_code,
    reason = "Dormant until shared Codex wake delivery is activated"
)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use gobby_agents::messaging::wake::WAKE_PROMPT;
use gobby_core::acp::codex::{CodexThreadActionError, QueuePage, QueuedSubmission, RecentTurn};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableMutation, mutate_locked_in};
use gobby_ingress::sessions::seat_search::Seat;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::session_liveness::codex_shared::binding::{
    CheckedActionError, CheckedQueue, OriginalWorkerLiveness, PassiveWorker,
    original_worker_liveness,
};
use crate::session_liveness::codex_shared::{
    CodexThreadSeatSnapshot, CodexThreadState, CodexWorkerEvidence,
};

#[cfg(test)]
mod reconciliation_tests;
#[cfg(test)]
mod wake_tests;

const WAKE_RECORD: &str = "_codex_thread_wake";
// rust-v0.177.4 clamps queue pages to THREAD_LIST_MAX_LIMIT.
const QUEUE_PAGE_LIMIT: u32 = 100;
const RECENT_TURN_LIMIT: u32 = 8;
const THREAD_UNPROVEN: &str = "codex_thread_unproven";
const THREAD_UNAVAILABLE: &str = "codex_thread_unavailable";
const TURN_OPEN: &str = "codex_turn_open";

// rust-v0.177.4 returns these codes for add failures before storing the item.
// A general internal error can occur after storing and is ambiguous.
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

#[derive(Clone, Deserialize, Serialize)]
struct StoredWake {
    message_id: Uuid,
    thread_id: String,
    terminal_id: Uuid,
    terminal_epoch: String,
    #[serde(with = "StoredWorker")]
    worker: Seat,
    generation: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Seat")]
struct StoredWorker {
    pid: u32,
    create_time: f64,
}

trait CheckedWake: CheckedWakeRecovery {
    fn preflight_add(&mut self) -> impl Future<Output = Result<(), CheckedActionError>> + Send;

    fn read_record(&mut self) -> impl Future<Output = anyhow::Result<Option<StoredWake>>> + Send;

    fn replace_record(
        &mut self,
        expected: Option<Uuid>,
        next: Option<&StoredWake>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    fn enqueue(
        &mut self,
        message_id: &str,
    ) -> impl Future<Output = Result<QueuedSubmission, CheckedActionError>> + Send;

    fn original_worker_is_dead(&self, worker: Seat) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WakeOutcome {
    Delivered,
    Refused(&'static str),
    Indeterminate,
}

#[derive(Default)]
pub(crate) struct WakeSender {
    lanes: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl WakeSender {
    /// One instance owns delivery lanes for the daemon. The captured seat is
    /// the caller's observed candidate; the checked queue rereads it at each request.
    pub(crate) async fn send_checked(
        &self,
        worker: &PassiveWorker,
        pool: &Pool,
        seat: &CodexThreadSeatSnapshot,
        budget: Duration,
    ) -> WakeOutcome {
        let deadline = Instant::now() + budget;
        let Ok(queue) = worker.checked_queue(pool, seat, budget) else {
            return WakeOutcome::Refused(THREAD_UNPROVEN);
        };
        let mut port = CheckedWakePort {
            queue,
            pool,
            session_id: seat.session_id,
            deadline,
        };
        timeout_at(deadline, self.send_serial(seat, &mut port))
            .await
            .unwrap_or(WakeOutcome::Indeterminate)
    }

    #[cfg(test)]
    async fn send(
        &self,
        seat: &CodexThreadSeatSnapshot,
        port: &mut impl CheckedWake,
        budget: Duration,
    ) -> WakeOutcome {
        tokio::time::timeout(budget, self.send_serial(seat, port))
            .await
            .unwrap_or(WakeOutcome::Indeterminate)
    }

    async fn send_serial(
        &self,
        seat: &CodexThreadSeatSnapshot,
        port: &mut impl CheckedWake,
    ) -> WakeOutcome {
        let CodexWorkerEvidence::Live {
            process,
            generation,
        } = seat.worker
        else {
            return WakeOutcome::Refused(THREAD_UNPROVEN);
        };
        if seat.state != CodexThreadState::Idle {
            return WakeOutcome::Refused(THREAD_UNPROVEN);
        }
        let lane = self.lane(&seat.thread_id);
        let _guard = lane.lock().await;
        if port.preflight_add().await.is_err() {
            return WakeOutcome::Refused(THREAD_UNPROVEN);
        }
        match port.read_record().await {
            Ok(Some(record)) => {
                if record.thread_id != seat.thread_id
                    || record.terminal_id != seat.terminal_id
                    || record.terminal_epoch != seat.terminal_epoch
                    || (record.worker != process && !port.original_worker_is_dead(record.worker))
                {
                    return WakeOutcome::Refused(THREAD_UNPROVEN);
                }
                // A persisted record cannot prove the add finished. A new generation or
                // a dead original worker does not fence an already forwarded request.
                let result = reconcile_wake(
                    port,
                    &record.message_id.to_string(),
                    PriorAdd::MayStillArrive,
                )
                .await;
                if result == Reconciliation::Indeterminate
                    || port
                        .replace_record(Some(record.message_id), None)
                        .await
                        .is_err()
                {
                    return WakeOutcome::Indeterminate;
                }
            }
            Ok(None) => {}
            Err(_) => return WakeOutcome::Indeterminate,
        }

        let record = StoredWake {
            message_id: Uuid::new_v4(),
            thread_id: seat.thread_id.clone(),
            terminal_id: seat.terminal_id,
            terminal_epoch: seat.terminal_epoch.clone(),
            worker: process,
            generation: generation.0,
        };
        if port.replace_record(None, Some(&record)).await.is_err() {
            return WakeOutcome::Refused(THREAD_UNAVAILABLE);
        }

        let message_id = record.message_id.to_string();
        let outcome = match port.enqueue(&message_id).await {
            Ok(submission) => match port.remove(&submission.id).await {
                Ok(true) => WakeOutcome::Refused(TURN_OPEN),
                Ok(false) if matches!(in_turn_history(port, &message_id).await, Ok(true)) => {
                    WakeOutcome::Delivered
                }
                Ok(false) | Err(_) => WakeOutcome::Indeterminate,
            },
            Err(CheckedActionError::AuthorityRefused | CheckedActionError::Recheck(_)) => {
                WakeOutcome::Refused(THREAD_UNPROVEN)
            }
            Err(CheckedActionError::Provider(CodexThreadActionError::Refused {
                code: INVALID_REQUEST | METHOD_NOT_FOUND | INVALID_PARAMS,
            })) => WakeOutcome::Refused(THREAD_UNAVAILABLE),
            Err(CheckedActionError::Provider(_)) => WakeOutcome::Indeterminate,
        };
        if outcome == WakeOutcome::Indeterminate
            || port
                .replace_record(Some(record.message_id), None)
                .await
                .is_err()
        {
            return WakeOutcome::Indeterminate;
        }
        outcome
    }

    fn lane(&self, thread_id: &str) -> Arc<AsyncMutex<()>> {
        let mut lanes = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lanes.retain(|_, lane| lane.strong_count() > 0);
        if let Some(lane) = lanes.get(thread_id).and_then(Weak::upgrade) {
            return lane;
        }
        let lane = Arc::new(AsyncMutex::new(()));
        lanes.insert(thread_id.to_owned(), Arc::downgrade(&lane));
        lane
    }
}

struct CheckedWakePort<'a> {
    queue: CheckedQueue<'a>,
    pool: &'a Pool,
    session_id: Uuid,
    deadline: Instant,
}

impl CheckedWakePort<'_> {
    async fn mutate_record<T>(
        &self,
        edit: impl FnOnce(&mut Map<String, Value>) -> (anyhow::Result<T>, bool),
    ) -> anyhow::Result<T> {
        let lock = SessionVariableMutation {
            session_id: self.session_id,
        };
        self.pool
            .fenced_transaction_until(self.deadline, Some(&lock), async |txn| {
                mutate_locked_in(txn, self.session_id, &[WAKE_RECORD], false, edit).await?
            })
            .await
    }
}

fn decode_wake_record(variables: &Map<String, Value>) -> anyhow::Result<Option<StoredWake>> {
    variables
        .get(WAKE_RECORD)
        .map(StoredWake::deserialize)
        .transpose()
        .map_err(Into::into)
}

impl CheckedWake for CheckedWakePort<'_> {
    async fn preflight_add(&mut self) -> Result<(), CheckedActionError> {
        self.queue.preflight_add().await
    }

    async fn read_record(&mut self) -> anyhow::Result<Option<StoredWake>> {
        self.mutate_record(|variables| (decode_wake_record(variables), false))
            .await
    }

    async fn replace_record(
        &mut self,
        expected: Option<Uuid>,
        next: Option<&StoredWake>,
    ) -> anyhow::Result<()> {
        let encoded = next.map(serde_json::to_value).transpose()?;
        self.mutate_record(|variables| {
            let result = decode_wake_record(variables).and_then(|current| {
                anyhow::ensure!(
                    current.map(|record| record.message_id) == expected,
                    "Codex wake record changed"
                );
                if let Some(value) = encoded {
                    variables.insert(WAKE_RECORD.to_owned(), value);
                } else {
                    variables.remove(WAKE_RECORD);
                }
                Ok(())
            });
            let changed = result.is_ok();
            (result, changed)
        })
        .await
    }

    async fn enqueue(&mut self, message_id: &str) -> Result<QueuedSubmission, CheckedActionError> {
        self.queue.queue_add_text(message_id, WAKE_PROMPT).await
    }

    fn original_worker_is_dead(&self, worker: Seat) -> bool {
        original_worker_liveness(worker) == OriginalWorkerLiveness::ProvenDead
    }
}

impl CheckedWakeRecovery for CheckedWakePort<'_> {
    async fn queue_page(
        &mut self,
        cursor: Option<&str>,
    ) -> Result<QueuePage, CodexThreadActionError> {
        self.queue
            .queue_list(cursor, QUEUE_PAGE_LIMIT)
            .await
            .map_err(recovery_error)
    }

    async fn recent_turns(&mut self) -> Result<Vec<RecentTurn>, CodexThreadActionError> {
        self.queue
            .recent_turns(RECENT_TURN_LIMIT)
            .await
            .map_err(recovery_error)
    }

    async fn remove(&mut self, submission_id: &str) -> Result<bool, CodexThreadActionError> {
        self.queue
            .queue_delete(submission_id)
            .await
            .map_err(recovery_error)
    }
}

fn recovery_error(error: CheckedActionError) -> CodexThreadActionError {
    match error {
        CheckedActionError::Provider(error) => error,
        CheckedActionError::AuthorityRefused | CheckedActionError::Recheck(_) => {
            CodexThreadActionError::UnknownOutcome
        }
    }
}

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
