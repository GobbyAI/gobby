//! Expire: end the live sessions of ended runs that a daemon stop did not park, on any machine,
//! as Python's step does. Each session has its own transaction, so one that cannot expire holds
//! back no other and a pass that is cut off keeps what it did.

use gobby_sessions::mutate::{RunSessionSnapshot, expire_run_session_in};
use gobby_tasks::write::WriteError;
use gobby_tasks::write::sweep::LIVE_STATUSES;
use uuid::Uuid;

use super::{ENDED, Pass, PassOutcome, col, settled_row};

/// The live sessions of ended runs.
const SESSIONS: &str = "SELECT r.id, r.status, r.terminal_reason, r.resume_metadata_json,
            s.id, s.status, s.updated_at
     FROM agent_runs r JOIN sessions s ON s.agent_run_id = r.id
     WHERE r.status = ANY($1) AND s.status = ANY($2)
     ORDER BY r.id, s.id";

/// The run again, held so that it stays ended until its session has expired.
const RUN: &str = "SELECT status, terminal_reason, resume_metadata_json
     FROM agent_runs WHERE id = $1 FOR SHARE";

pub(super) async fn expire(pass: &Pass<'_>, outcome: &mut PassOutcome) {
    let sessions = match read(pass).await {
        Ok(sessions) => sessions,
        Err(error) => {
            outcome.fail(error);
            return;
        }
    };
    for (run, session) in sessions {
        match expire_one(pass, run, &session).await {
            Ok(expired) => outcome.expired += expired,
            Err(error) => {
                let refusal = match &error {
                    WriteError::Transaction(error) => error.refusal(),
                    _ => None,
                };
                let Some(sqlstate) = refusal else {
                    outcome.fail(error);
                    return;
                };
                tracing::warn!(session_id = %session.id, sqlstate, "a session could not be expired");
            }
        }
    }
}

async fn expire_one(
    pass: &Pass<'_>,
    run: Uuid,
    session: &RunSessionSnapshot,
) -> Result<u64, WriteError> {
    pass.pool
        .fenced_transaction(None, async |tx| match tx.query_opt(RUN, &[&run]).await? {
            Some(row) if settled_row(&row, 0)? => {
                Ok(expire_run_session_in(tx, run, session, pass.sessions.clone()).await?)
            }
            _ => Ok(0),
        })
        .await
}

async fn read(pass: &Pass<'_>) -> Result<Vec<(Uuid, RunSessionSnapshot)>, WriteError> {
    pass.pool
        .transaction(None, async |tx| {
            let mut sessions = Vec::new();
            for row in tx.query(SESSIONS, &[&ENDED, &LIVE_STATUSES]).await? {
                if settled_row(&row, 1)? {
                    sessions.push((
                        col(&row, 0)?,
                        RunSessionSnapshot {
                            id: col(&row, 4)?,
                            status: col(&row, 5)?,
                            updated_at: col(&row, 6)?,
                        },
                    ));
                }
            }
            Ok(sessions)
        })
        .await
}
