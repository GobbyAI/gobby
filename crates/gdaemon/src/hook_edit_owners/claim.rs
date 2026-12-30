//! Read task claims and hold the task row while edit attribution commits.

use std::fmt;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{
    Armed, BoundedError, BoundedScope, Origin, Transaction, TransactionError,
};
use serde_json::{Map, Value};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

#[cfg(test)]
use super::claim_retry_probe;

pub(super) const CLAIM_BUDGET: Duration = Duration::from_millis(250);
const CLAIM_RETRY: Duration = Duration::from_millis(25);
const CLAIM: &str = "SELECT id FROM tasks WHERE id = $1 AND project_id = $2
     AND claimed_by_session_id = $3 AND closed_at IS NULL";

const LOCK_TIMEOUT: &str = "canceling statement due to lock timeout";
const STATEMENT_TIMEOUT: &str = "canceling statement due to statement timeout";

/// The claim budget ran out before the claimed task row was held. The transaction that met it
/// rolls back, so its caller may retry without double credit.
#[derive(Debug)]
pub struct ClaimSpent;

impl fmt::Display for ClaimSpent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the claim budget ran out before the claimed task row was held")
    }
}

impl std::error::Error for ClaimSpent {}

pub(crate) fn structured_claim_wait(values: &Map<String, Value>) -> Duration {
    values
        .get("hooks.edit_claim_wait_ms")
        .and_then(Value::as_u64)
        .filter(|millis| *millis > 0)
        .map_or(CLAIM_BUDGET, Duration::from_millis)
}

/// An unlocked read: the claim can end at any time after it.
pub(super) async fn claim_is_current(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    task: &str,
) -> anyhow::Result<bool> {
    let Ok(task) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    Ok(tx
        .query_opt(CLAIM, &[&task, &project, &session])
        .await?
        .is_some())
}

#[derive(Clone, Copy)]
pub(super) enum ClaimLimit {
    Structured,
    ClaimBudget,
    DirectDelivery,
    ShellDelivery,
}

/// Hold the claim row until the transaction ends or confirm it has gone. A spent structured
/// budget or cutoff leaves the edit unsettled. Legacy modes retain their delivery semantics.
///
/// Use READ COMMITTED and skip locked rows. A release can take the task row before the
/// session-variable lock held by this caller.
pub(super) async fn hold_claim_with_limit(
    claims: &BoundedScope<'_, '_>,
    session: Uuid,
    project: Uuid,
    task: &str,
    until: Instant,
    limit: ClaimLimit,
) -> anyhow::Result<bool> {
    let Ok(id) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    let hold = format!("{CLAIM} FOR SHARE SKIP LOCKED");
    #[cfg(not(test))]
    let clock = Instant::now;
    #[cfg(test)]
    let clock = claim_retry_probe::now;
    let structured = matches!(limit, ClaimLimit::Structured);
    let remaining = || until.saturating_duration_since(clock());
    let spent = || {
        if structured {
            remaining().is_zero()
        } else {
            remaining() < CLAIM_RETRY
        }
    };
    let fails = |error| {
        claim_error(
            error,
            matches!(limit, ClaimLimit::ClaimBudget | ClaimLimit::Structured),
        )
    };
    while !spent() {
        if claims
            .query_opt(&hold, &[&id, &project, &session])
            .await
            .map_err(fails)?
            .is_some()
        {
            return Ok(true);
        }
        if spent() {
            break;
        }
        if claims
            .query_opt(CLAIM, &[&id, &project, &session])
            .await
            .map_err(fails)?
            .is_none()
        {
            return Ok(false);
        }
        #[cfg(test)]
        claim_retry_probe::selected();
        if spent() {
            break;
        }
        let delay = if structured {
            CLAIM_RETRY.min(remaining())
        } else {
            CLAIM_RETRY
        };
        tokio::time::sleep(delay).await;
    }
    #[cfg(test)]
    claim_retry_probe::last_window();
    match limit {
        ClaimLimit::Structured => Err(ClaimSpent.into()),
        // The selected task may still be claimed. An exhausted delivery cannot downgrade it.
        ClaimLimit::ShellDelivery => Err(TransactionError::DeadlinePassed.into()),
        ClaimLimit::ClaimBudget | ClaimLimit::DirectDelivery => {
            tracing::warn!(session_id = %session, task_id = %id, "no time left to hold the claimed task row; recording the edit as unclaimed");
            Ok(false)
        }
    }
}

/// A failed claim query, as far as the claim budget is concerned.
#[derive(Debug)]
enum Failure<'a> {
    /// A deadline check refused the query, so nothing more was sent.
    Refused,
    /// The server failed a statement after its setter had armed `armed`.
    Server {
        code: &'a SqlState,
        message: &'a str,
        armed: Armed,
    },
    Other,
}

fn failure(origin: Option<Origin>, error: &TransactionError) -> Failure<'_> {
    match (origin, error) {
        (Some(Origin::Refused(_)), TransactionError::DeadlinePassed) => Failure::Refused,
        (Some(Origin::Armed(armed)), TransactionError::Server(error)) => error
            .as_db_error()
            .map_or(Failure::Other, |db| Failure::Server {
                code: db.code(),
                message: db.message(),
                armed,
            }),
        _ => Failure::Other,
    }
}

/// Whether `failure` is the claim budget running out. `owned` says the budget, not an outer
/// deadline, bounded the scope. A server error counts only as the bound the budget armed,
/// firing with PostgreSQL's English text: a stricter saved timeout, a cancel from anywhere else
/// or a translated message is not proof, so it stays fatal.
fn spent(failure: &Failure<'_>, owned: bool) -> bool {
    owned
        && match *failure {
            Failure::Refused => true,
            Failure::Server {
                code,
                message,
                armed,
            } => {
                (*code == SqlState::LOCK_NOT_AVAILABLE
                    && message == LOCK_TIMEOUT
                    && armed.lock_from_cap)
                    || (*code == SqlState::QUERY_CANCELED
                        && message == STATEMENT_TIMEOUT
                        && armed.statement_from_cap)
            }
            Failure::Other => false,
        }
}

/// The error a claim query's failure ends its settlement with: [`ClaimSpent`] when the claim
/// budget ran out, else the query's own error.
fn claim_error(bounded: BoundedError, owned: bool) -> anyhow::Error {
    if spent(&failure(bounded.origin, &bounded.error), owned) {
        tracing::warn!(origin = ?bounded.origin, "the claim budget ran out inside a try");
        ClaimSpent.into()
    } else {
        bounded.error.into()
    }
}

#[cfg(test)]
mod tests {
    use gobby_core::postgres_pool::{Refusal, Stage};

    use super::*;

    #[test]
    fn structured_claim_wait_reads_the_live_milliseconds_or_uses_250() {
        assert_eq!(
            structured_claim_wait(&Map::new()),
            Duration::from_millis(250)
        );
        let values = Map::from_iter([("hooks.edit_claim_wait_ms".to_owned(), 10.into())]);
        assert_eq!(structured_claim_wait(&values), Duration::from_millis(10));
    }

    const BOTH_CAPS: Armed = Armed {
        stage: Stage::Execute,
        lock_from_cap: true,
        statement_from_cap: true,
    };

    fn server(code: &SqlState, message: &str, armed: Armed) -> bool {
        spent(
            &Failure::Server {
                code,
                message,
                armed,
            },
            true,
        )
    }

    #[test]
    fn a_lock_timeout_the_budget_armed_is_spent() {
        assert!(server(
            &SqlState::LOCK_NOT_AVAILABLE,
            LOCK_TIMEOUT,
            BOTH_CAPS
        ));
    }

    #[test]
    fn a_statement_timeout_the_budget_armed_is_spent() {
        assert!(server(
            &SqlState::QUERY_CANCELED,
            STATEMENT_TIMEOUT,
            BOTH_CAPS
        ));
    }

    #[test]
    fn a_failure_with_no_origin_is_fatal() {
        let error = TransactionError::DeadlinePassed;
        assert!(!spent(&failure(None, &error), true));
    }

    #[test]
    fn a_timeout_under_a_stricter_saved_bound_is_fatal() {
        let saved = Armed {
            stage: Stage::Prepare,
            lock_from_cap: false,
            statement_from_cap: false,
        };
        assert!(!server(&SqlState::LOCK_NOT_AVAILABLE, LOCK_TIMEOUT, saved));
        assert!(!server(&SqlState::QUERY_CANCELED, STATEMENT_TIMEOUT, saved));
    }

    #[test]
    fn a_refusal_is_spent_only_under_the_claim_budget() {
        let refused = || BoundedError {
            origin: Some(Origin::Refused(Refusal::Save)),
            error: TransactionError::DeadlinePassed,
        };

        assert!(claim_error(refused(), true).is::<ClaimSpent>());
        let outer = claim_error(refused(), false);
        assert!(
            matches!(outer.downcast_ref(), Some(TransactionError::DeadlinePassed)),
            "{outer:#}"
        );
    }

    #[test]
    fn a_cancel_from_elsewhere_is_fatal() {
        assert!(!server(
            &SqlState::QUERY_CANCELED,
            "canceling statement due to user request",
            BOTH_CAPS
        ));
    }

    #[test]
    fn a_translated_timeout_is_fatal() {
        assert!(!server(
            &SqlState::QUERY_CANCELED,
            "Anweisung wird storniert wegen Zeitüberschreitung",
            BOTH_CAPS
        ));
    }

    #[test]
    fn a_deadlock_is_fatal() {
        assert!(!server(
            &SqlState::T_R_DEADLOCK_DETECTED,
            "deadlock detected",
            BOTH_CAPS
        ));
    }
}
