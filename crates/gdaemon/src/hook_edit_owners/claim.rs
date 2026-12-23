//! Which failures of a claim query mean the claim budget ran out. An edit whose claim ran out
//! is recorded once more, unclaimed; every other failure stays the settlement's error.

use std::fmt;

use gobby_core::postgres_pool::{Armed, BoundedError, Origin, TransactionError};
use tokio_postgres::error::SqlState;

const LOCK_TIMEOUT: &str = "canceling statement due to lock timeout";
const STATEMENT_TIMEOUT: &str = "canceling statement due to statement timeout";

/// The claim budget ran out before the claimed task row was held. The transaction that met it
/// rolls back, so its caller may record the edit once more, unclaimed.
#[derive(Debug)]
pub struct ClaimSpent;

impl fmt::Display for ClaimSpent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the claim budget ran out before the claimed task row was held")
    }
}

impl std::error::Error for ClaimSpent {}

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
pub(super) fn claim_error(bounded: BoundedError, owned: bool) -> anyhow::Error {
    if spent(&failure(bounded.origin, &bounded.error), owned) {
        tracing::warn!(origin = ?bounded.origin, error = %bounded.error, "the claim budget ran out inside a try");
        ClaimSpent.into()
    } else {
        bounded.error.into()
    }
}

#[cfg(test)]
mod tests {
    use gobby_core::postgres_pool::{Refusal, Stage};

    use super::*;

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
