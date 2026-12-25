//! Expire: end the live sessions of ended runs that a daemon stop did not park, on any machine,
//! as Python's step does.

use gobby_sessions::mutate::{RunSessionOutcome, transition_run_sessions_in};
use gobby_tasks::write::WriteError;
use gobby_tasks::write::sweep::LIVE_STATUSES;
use uuid::Uuid;

use super::{ENDED, Pass, PassOutcome, col, settled_row};

/// The ended runs with a live session.
const RUNS: &str = "SELECT r.id, r.status, r.terminal_reason, r.resume_metadata_json
     FROM agent_runs r
     WHERE r.status = ANY($1)
       AND EXISTS (SELECT 1 FROM sessions s
                   WHERE s.agent_run_id = r.id AND s.status = ANY($2))
     ORDER BY r.id";

pub(super) async fn expire(pass: &Pass<'_>, outcome: &mut PassOutcome) {
    let runs = match read(pass).await {
        Ok(runs) => runs,
        Err(error) => {
            outcome.fail(error);
            return;
        }
    };
    if runs.is_empty() {
        return;
    }
    let expired = pass
        .pool
        .fenced_transaction(None, async |tx| {
            let mut expired = 0;
            for run in &runs {
                expired += transition_run_sessions_in(
                    tx,
                    *run,
                    RunSessionOutcome::Expired,
                    pass.sessions.clone(),
                )
                .await
                .map_err(|error| error.to_string())?;
            }
            Ok::<_, ExpireError>(expired)
        })
        .await;
    match expired {
        Ok(expired) => outcome.expired += expired,
        Err(ExpireError(error)) => outcome.fail(error),
    }
}

async fn read(pass: &Pass<'_>) -> Result<Vec<Uuid>, WriteError> {
    pass.pool
        .transaction(None, async |tx| {
            let mut runs = Vec::new();
            for row in tx.query(RUNS, &[&ENDED, &LIVE_STATUSES]).await? {
                if settled_row(&row, 1)? {
                    runs.push(col(&row, 0)?);
                }
            }
            Ok(runs)
        })
        .await
}

/// A failed expiry, as text: the sessions crate's error or the transaction's.
struct ExpireError(String);

impl From<String> for ExpireError {
    fn from(error: String) -> Self {
        Self(error)
    }
}

impl From<gobby_core::postgres_pool::TransactionError> for ExpireError {
    fn from(error: gobby_core::postgres_pool::TransactionError) -> Self {
        Self(error.to_string())
    }
}
