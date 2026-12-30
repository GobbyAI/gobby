//! The mark of a session start that has not finished.
//!
//! The hook that writes a session's row for its start marks the row in the same transaction, and
//! the receipt that carries the finished start removes the mark in its own. A start that ran out
//! of time or failed therefore leaves its mark, and the first hook after that delivery's deadline
//! takes it and runs the start once more.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use serde_json::Value;
use uuid::Uuid;

use super::{DomainError, HookRows};

/// The session variable that holds the end of the starting hook's deadline. Until then that hook
/// may still run its start. The value also tells one delivery's mark from another's.
const UNFINISHED: &str = "_session_start_unfinished";

/// What one delivery knows of its session's start.
#[derive(Default)]
pub(super) struct StartMark {
    until: Option<String>,
    finished: AtomicBool,
    /// The session whose unfinished start this delivery took.
    repeat: OnceLock<Uuid>,
    settled: AtomicBool,
}

/// Also logs for a delivery that its deadline cut off.
impl Drop for StartMark {
    fn drop(&mut self) {
        if let Some(session_id) = self.repeat.get()
            && !*self.settled.get_mut()
        {
            tracing::error!(%session_id, "session start did not finish on its repeat");
        }
    }
}

impl HookRows<'_> {
    /// Marks the start of every session row this delivery registers or refreshes, until
    /// `deadline`. Without one it marks none: a replay runs again until it ends.
    pub fn starting_until(mut self, deadline: Option<Instant>) -> Self {
        self.start.until = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            (Utc::now() + left).to_rfc3339_opts(SecondsFormat::Micros, true)
        });
        self
    }

    /// Marks `session_id`'s start in the transaction that writes its row.
    pub(super) async fn mark_start(
        &self,
        tx: &Transaction<'_>,
        session_id: Uuid,
    ) -> Result<(), SessionVariableError> {
        let Some(until) = &self.start.until else {
            return Ok(());
        };
        mutate_in(tx, session_id, &[UNFINISHED], false, |variables| {
            variables.insert(UNFINISHED.into(), Value::String(until.clone()));
            ((), true)
        })
        .await
    }

    /// Whether an earlier hook left `session_id`'s start unfinished and can no longer run it. A
    /// delivery that marks no start of its own leaves it to the next one that does.
    pub async fn start_due(&self, session_id: Uuid) -> Result<bool, DomainError> {
        if self.start.until.is_none() {
            return Ok(false);
        }
        self.pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let row = tx
                    .query_opt(
                        "SELECT variables ->> $1::text FROM session_variables
                         WHERE session_id = $2",
                        &[&UNFINISHED, &session_id],
                    )
                    .await?;
                Ok(row
                    .and_then(|row| row.get::<_, Option<String>>(0))
                    .is_some_and(|until| is_past(&until)))
            })
            .await
            .map_err(DomainError::internal)
    }

    /// Takes the unfinished start of `session_id`; of several hooks, one gets it. The mark is gone
    /// before the start runs, so a start gets one repeat.
    pub async fn take_start(&self, session_id: Uuid) -> Result<bool, DomainError> {
        let taken = self
            .pool
            .transaction(None, async |tx| -> Result<_, SessionVariableError> {
                mutate_in(tx, session_id, &[UNFINISHED], false, |variables| {
                    let due = variables
                        .get(UNFINISHED)
                        .and_then(Value::as_str)
                        .is_some_and(is_past);
                    if due {
                        variables.remove(UNFINISHED);
                    }
                    (due, due)
                })
                .await
            })
            .await
            .map_err(DomainError::internal)?;
        if taken {
            let _ = self.start.repeat.set(session_id);
        }
        Ok(taken)
    }

    /// The delivery's start ran to its end, or waits for a work prompt.
    pub fn finish_start(&self) {
        self.start.finished.store(true, Ordering::Relaxed);
    }

    /// The mark the delivery's receipt removes, once its start has finished.
    pub fn finished_start(&self) -> Option<&str> {
        let finished = self.start.finished.load(Ordering::Relaxed);
        self.start.until.as_deref().filter(|_| finished)
    }

    /// Removes the finished start's mark for a delivery that gets no receipt.
    pub async fn clear_finished_start(&self, session_id: Uuid) -> Result<(), DomainError> {
        let Some(until) = self.finished_start() else {
            return Ok(());
        };
        self.pool
            .transaction(None, async |tx| clear_start(tx, session_id, until).await)
            .await
            .map_err(DomainError::internal)
    }

    /// The delivery is past its receipt, so a start that finished is not lost any more.
    pub fn settle_start(&self) {
        let finished = self.start.finished.load(Ordering::Relaxed);
        self.start.settled.store(finished, Ordering::Relaxed);
    }
}

/// Removes the mark `until` of `session_id`, and no other delivery's. It takes the session's
/// variable lock, which comes ahead of the session row and its receipts.
pub async fn clear_start(
    tx: &Transaction<'_>,
    session_id: Uuid,
    until: &str,
) -> Result<(), SessionVariableError> {
    mutate_in(tx, session_id, &[UNFINISHED], false, |variables| {
        let own = variables.get(UNFINISHED).and_then(Value::as_str) == Some(until);
        if own {
            variables.remove(UNFINISHED);
        }
        ((), own)
    })
    .await
}

fn is_past(until: &str) -> bool {
    DateTime::parse_from_rfc3339(until).is_ok_and(|until| Utc::now() > until)
}
