//! Which session row a hook of an agent run may use, and the two changes of conversation it may
//! make: a spawned seat's first hook binds its stored row, and a proven compact moves it.

use chrono::Utc;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::preparation_reads::{CompactSelection, compact_selection_in, matches_process};
use super::{HookRows, cacheable, locked_row};
use crate::model::SessionRow;
use crate::mutate::SessionLock;
use crate::store::session_row;

const TERMINAL: &str = "terminal";

/// How a `SessionStart` says it began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunStart {
    Clear,
    Compact,
    Other,
}

/// A hook of a verified run that names a conversation.
#[derive(Clone, Copy)]
pub struct RunHook<'a> {
    pub run: Uuid,
    /// The session the run's token names.
    pub token_session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub source: &'a str,
    pub conversation: &'a str,
    /// The CLI chooses its own conversation, so its stored row waits for the first hook.
    pub chooses: bool,
    /// Set for a `SessionStart`.
    pub start: Option<RunStart>,
    /// The process the kernel proved to be the caller, as a terminal context holds it.
    pub process: Option<&'a Map<String, Value>>,
}

/// What a run's hook may do.
#[derive(Debug)]
pub enum RunRow {
    /// The hook uses the run's own row, or the run has none recorded yet.
    Allowed,
    /// The run's row moved from this conversation to the reported one.
    Moved {
        from: String,
    },
    /// The proven seat of the run cleared its conversation, which ends the run.
    Cleared(Box<SessionRow>),
    Refused,
}

/// The child recorded for a run, and whether the run is still going.
pub struct RecordedRun {
    pub child: Uuid,
    pub active: bool,
}

impl HookRows<'_> {
    /// Decides which row the hook may use. The checks and the write share this one transaction,
    /// which an armed pool runs under its write fence.
    pub async fn run_row(&self, hook: RunHook<'_>) -> Result<RunRow, DomainError> {
        self.pool
            .transaction(None, async |tx| run_row_in(tx, &hook).await)
            .await
            .map_err(DomainError::internal)
    }

    /// The child recorded for the run a queued hook names, unproven: it may only hold the hook to
    /// that child. `None` for an unknown run and for one with no child yet.
    pub async fn recorded_run(&self, run: Uuid) -> Result<Option<RecordedRun>, DomainError> {
        self.pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                let row = tx
                    .query_opt(
                        "SELECT child_session_id, status IN ('queued', 'pending', 'running')
                           FROM agent_runs WHERE id = $1 AND child_session_id IS NOT NULL",
                        &[&run],
                    )
                    .await?;
                Ok(match row {
                    Some(row) => Some(RecordedRun {
                        child: row.try_get(0)?,
                        active: row.try_get(1)?,
                    }),
                    None => None,
                })
            })
            .await
            .map_err(DomainError::internal)
    }

    /// Whether a session of `source` other than `named` holds `conversation`.
    pub async fn another_holds(
        &self,
        source: &str,
        conversation: &str,
        named: Option<Uuid>,
    ) -> Result<bool, DomainError> {
        self.pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                Ok(tx
                    .query_opt(
                        "SELECT 1 FROM sessions WHERE source = $1 AND external_id = $2
                            AND id IS DISTINCT FROM $3 LIMIT 1",
                        &[&source, &conversation, &named],
                    )
                    .await?
                    .is_some())
            })
            .await
            .map_err(DomainError::internal)
    }
}

async fn run_row_in(tx: &Transaction<'_>, hook: &RunHook<'_>) -> Result<RunRow, TransactionError> {
    let Some(child) = child_of(tx, hook).await? else {
        // The run has no session yet: it may create one, and use no other session's.
        return Ok(if taken(tx, hook, hook.token_session).await? {
            RunRow::Refused
        } else {
            RunRow::Allowed
        });
    };
    if owns(tx, hook, child).await? {
        return Ok(RunRow::Allowed);
    }
    // Every change of a conversation takes the registration lock first and the row lock second.
    tx.acquire_lock(&SessionLock::Registration {
        external_id: hook.conversation,
        source: hook.source,
        session_type: TERMINAL,
    })
    .await?;
    let Some(row) = locked_row(tx, child).await? else {
        return Ok(RunRow::Refused);
    };
    // Another hook of the run may have made the change while this one waited.
    if owns(tx, hook, child).await? {
        return Ok(RunRow::Allowed);
    }
    if !is_live_child(tx, hook, &row).await? {
        return Ok(RunRow::Refused);
    }
    let seat = hook
        .process
        .filter(|process| matches_process(row.terminal_context.as_ref(), process));
    if hook.start == Some(RunStart::Clear) && seat.is_some() && cacheable(&row) {
        return Ok(RunRow::Cleared(Box::new(row)));
    }
    let unbound = hook.chooses && row.external_id == row.id.to_string();
    if unbound && !cacheable(&row) {
        // The start path answers a start over an ended row, and stores nothing for it.
        return Ok(if hook.start.is_some() && !taken(tx, hook, child).await? {
            RunRow::Allowed
        } else {
            RunRow::Refused
        });
    }
    let compacted = match seat {
        Some(process) if hook.start == Some(RunStart::Compact) => matches!(
            compact_selection_in(tx, hook.machine, hook.project, hook.source, process).await?,
            CompactSelection::Candidate(candidate) if candidate.id == child
        ),
        _ => false,
    };
    if !(unbound || compacted) || taken(tx, hook, child).await? {
        return Ok(RunRow::Refused);
    }
    // The stored transcript is the old conversation's, so it goes with it.
    tx.execute(
        "UPDATE sessions SET external_id = $2, transcript_path = NULL, updated_at = $3
          WHERE id = $1",
        &[&child, &hook.conversation, &Utc::now()],
    )
    .await?;
    Ok(if unbound {
        RunRow::Allowed
    } else {
        RunRow::Moved {
            from: row.external_id,
        }
    })
}

/// The run's recorded child. A spawn may record it only after the CLI has started; until then it
/// is the session of the run's token, if that session names the run.
async fn child_of(
    tx: &Transaction<'_>,
    hook: &RunHook<'_>,
) -> Result<Option<Uuid>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT COALESCE(r.child_session_id, s.id)
               FROM agent_runs r LEFT JOIN sessions s ON s.id = $2 AND s.agent_run_id = r.id
              WHERE r.id = $1",
            &[&hook.run, &hook.token_session],
        )
        .await?;
    Ok(match row {
        Some(row) => row.try_get(0)?,
        None => None,
    })
}

/// Whether the reported conversation is the run's own: its child's, when the child names the run
/// back, or that of the session its token names, for a late hook from before a clear.
async fn owns(
    tx: &Transaction<'_>,
    hook: &RunHook<'_>,
    child: Uuid,
) -> Result<bool, TransactionError> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM sessions
              WHERE source = $1 AND external_id = $2
                AND ((id = $3 AND agent_run_id = $4) OR id = $5)",
            &[
                &hook.source,
                &hook.conversation,
                &child,
                &hook.run,
                &hook.token_session,
            ],
        )
        .await?
        .is_some())
}

/// Whether `row` is the terminal seat of the live run: each names the other, on the token's
/// machine, in its project and of the hook's CLI.
async fn is_live_child(
    tx: &Transaction<'_>,
    hook: &RunHook<'_>,
    row: &SessionRow,
) -> Result<bool, TransactionError> {
    if row.agent_run_id != Some(hook.run)
        || row.machine_id != hook.machine
        || row.project_id != hook.project
        || row.source != hook.source
        || row.session_type != TERMINAL
    {
        return Ok(false);
    }
    Ok(tx
        .query_opt(
            "SELECT 1 FROM agent_runs
              WHERE id = $1 AND COALESCE(child_session_id, $2) = $2 AND machine_id = $3
                AND status IN ('pending', 'running')",
            &[&hook.run, &row.id, &hook.machine],
        )
        .await?
        .is_some())
}

/// Whether the reported conversation belongs to another session: one of the CLI holds it, in any
/// project and any status, or it is another session's id.
async fn taken(
    tx: &Transaction<'_>,
    hook: &RunHook<'_>,
    child: Uuid,
) -> Result<bool, TransactionError> {
    let held = tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE source = $1 AND external_id = $2 AND id <> $3 LIMIT 1",
            &[&hook.source, &hook.conversation, &child],
        )
        .await?
        .is_some();
    Ok(held
        || match Uuid::parse_str(hook.conversation) {
            Ok(id) if id != child => session_row(tx, id).await?.is_some(),
            _ => false,
        })
}
