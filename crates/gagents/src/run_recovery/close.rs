//! Close: mark exited the terminals of this machine's ended runs that the host no longer holds,
//! stopping a held one unless its run is kept.

use gobby_tasks::write::WriteError;
use uuid::Uuid;

use super::host::{Answer, Host};
use super::{ENDED, PassOutcome, col, settled_row};
use crate::capture::TerminalIncarnation;

/// The open terminals of this machine's ended runs, each run's own, in (run, terminal) order
/// after the cursor `($4, $5)`.
const CANDIDATES: &str = "SELECT r.id, t.id, t.attempt_generation, t.host_epoch,
        r.status, r.terminal_reason, r.resume_metadata_json
     FROM terminals t JOIN agent_runs r ON r.terminal_id = t.id
     WHERE t.machine_id = $1
       AND t.state IN ('pending', 'live', 'orphaned')
       AND r.status = ANY($2)
       AND NOT (t.id = ANY($3))
       AND ($4::uuid IS NULL OR (r.id, t.id) > ($4::uuid, $5::uuid))
     ORDER BY r.id, t.id";

/// The fenced exit of the attempt that was asked about.
const MARK_EXITED: &str = "UPDATE terminals SET state = 'exited', updated_at = now()
     WHERE id = $1 AND state IN ('pending', 'live', 'orphaned')
       AND attempt_generation = $2 AND host_epoch IS NOT DISTINCT FROM $3";

struct Candidate {
    run_id: Uuid,
    success: bool,
    terminal: TerminalIncarnation,
}

/// Close after `cursor`, and answer where the next pass starts.
pub(super) async fn close(
    host: &Host<'_, '_>,
    cursor: Option<(Uuid, Uuid)>,
    outcome: &mut PassOutcome,
) -> Option<(Uuid, Uuid)> {
    let candidates = match read(host, cursor).await {
        Ok(candidates) => candidates,
        Err(error) => {
            outcome.fail(error);
            return cursor;
        }
    };
    let mut last = cursor;
    for candidate in candidates {
        let answer = host
            .settle(
                candidate.run_id,
                candidate.success,
                &candidate.terminal,
                outcome,
            )
            .await;
        match answer {
            Answer::Unasked => return last,
            Answer::Held => {}
            Answer::Absent => match mark_exited(host, &candidate.terminal).await {
                Ok(true) => outcome.closed.push(candidate.terminal.terminal_id),
                Ok(false) => {}
                Err(error) => outcome.fail(error),
            },
        }
        last = Some((candidate.run_id, candidate.terminal.terminal_id));
    }
    None
}

async fn read(
    host: &Host<'_, '_>,
    cursor: Option<(Uuid, Uuid)>,
) -> Result<Vec<Candidate>, WriteError> {
    let pass = host.pass;
    let (after_run, after_terminal) = cursor.unzip();
    pass.pool
        .transaction(None, async |tx| {
            let mut candidates = Vec::new();
            let rows = tx
                .query(
                    CANDIDATES,
                    &[
                        &pass.machine_id,
                        &ENDED,
                        &pass.held_terminals,
                        &after_run,
                        &after_terminal,
                    ],
                )
                .await?;
            for row in rows {
                if !settled_row(&row, 4)? {
                    continue;
                }
                let status: String = col(&row, 4)?;
                candidates.push(Candidate {
                    run_id: col(&row, 0)?,
                    success: status == "success",
                    terminal: TerminalIncarnation {
                        terminal_id: col(&row, 1)?,
                        attempt_generation: col(&row, 2)?,
                        host_epoch: col(&row, 3)?,
                    },
                });
            }
            Ok(candidates)
        })
        .await
}

async fn mark_exited(
    host: &Host<'_, '_>,
    terminal: &TerminalIncarnation,
) -> Result<bool, WriteError> {
    host.pass
        .pool
        .fenced_transaction(None, async |tx| {
            Ok::<_, WriteError>(
                tx.execute(
                    MARK_EXITED,
                    &[
                        &terminal.terminal_id,
                        &terminal.attempt_generation,
                        &terminal.host_epoch,
                    ],
                )
                .await?
                    == 1,
            )
        })
        .await
}
