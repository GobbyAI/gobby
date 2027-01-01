//! Attempt-bound admission for remote termination through the shared run lifecycle.

#[cfg(test)]
pub mod loop_checkpoint;

use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::capture::{
    RunTerminal, RunTermination, StopFailure, TerminalIncarnation, end_admitted_run, stop_recorded,
};
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{RunReadError, TerminalAction};
use crate::termination::{Admitted, CaptureState, IntentOutcome, TerminationIntent, store_intent};

pub struct TerminationRun<'a> {
    pub id: Uuid,
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub agent_name: Option<&'a str>,
    pub child_session_id: Option<Uuid>,
    pub terminal_id: Option<&'a str>,
    pub pid: Option<i64>,
    pub started_at: Option<DateTime<Utc>>,
    pub timeout_seconds: Option<f64>,
    pub turns_used: i64,
    pub tool_calls_count: i64,
}

pub struct TerminationSession<'a> {
    pub id: Uuid,
    pub external_id: &'a str,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub context_injected: bool,
    pub message_count: i32,
    pub turn_count: i32,
    pub tool_call_count: i32,
    pub transcript_path: Option<&'a str>,
    pub transcript_processed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TerminationVerdict {
    Retry,
    DoNothing,
    End {
        action: TerminalAction,
        reason: String,
    },
}

pub struct RemoteCheckpoint<'a> {
    pub ref_name: &'a str,
    pub commit_sha: &'a str,
    pub parent_sha: &'a str,
    pub files_changed: u64,
    pub message: &'a str,
}

pub struct RemoteTermination<'a> {
    pub machine_id: Uuid,
    pub run_id: Uuid,
    pub terminal: Option<&'a dyn RunTerminal>,
    pub completion: Option<&'a dyn CompletionDelivery>,
    pub held_terminals: &'a [Uuid],
    pub checkpoint: Option<RemoteCheckpoint<'a>>,
}

pub enum RemoteTerminationOutcome {
    NotFound,
    DoNothing,
    Retry,
    Terminated,
}

struct Recorded {
    state: CaptureState,
    admitted: Admitted,
    terminal: TerminalIncarnation,
    action: TerminalAction,
    reason: Option<String>,
    counters: [i32; 2],
}

enum Admission {
    Refused(RemoteTerminationOutcome),
    Recorded(Box<Recorded>),
}

use RemoteTerminationOutcome::{DoNothing, NotFound, Retry, Terminated};

pub async fn terminate_remote(
    pool: &Pool,
    sessions: StatusSink,
    request: &RemoteTermination<'_>,
    classify: impl FnOnce(&TerminationRun<'_>, Option<&TerminationSession<'_>>) -> TerminationVerdict
    + Send,
    publish_tail: impl FnOnce(Uuid) + Send,
) -> Result<RemoteTerminationOutcome, StopFailure> {
    let admission = pool
        .fenced_transaction(None, async |tx| {
            admit(tx, request, classify, publish_tail).await
        })
        .await
        .map_err(StopFailure::Storage)?;
    let recorded = match admission {
        Admission::Refused(outcome) => return Ok(outcome),
        Admission::Recorded(recorded) => *recorded,
    };
    let Some(terminal) = request.terminal else {
        return Ok(Retry);
    };
    let intent = TerminationIntent {
        run_id: request.run_id,
        action: recorded.action,
        reason: recorded.reason.as_deref(),
        result_prefix: None,
    };
    let stopped = stop_recorded(
        pool,
        terminal,
        &intent,
        recorded.state,
        Some(&recorded.admitted),
        Some(&recorded.terminal),
    )
    .await?;
    let ending = RunTermination {
        intent,
        terminal_reason: None,
        close_details: None,
        counters: recorded.counters,
        sandbox_violations: None,
        held_terminals: request.held_terminals,
    };
    let (ended, _) = end_admitted_run(
        pool,
        sessions,
        &ending,
        &stopped,
        None,
        Some(&recorded.admitted),
    )
    .await?;
    if !ended.ended_here {
        return Ok(Retry);
    }
    if let Some(delivery) = request.completion
        && delivery
            .deliver_completion(CompletionHandoff::Existing {
                run_id: request.run_id,
                message: None,
            })
            .await
            .is_err()
    {
        tracing::warn!(run_id = %request.run_id, "remote_termination_completion_refused");
    }
    Ok(Terminated)
}

async fn admit(
    tx: &Transaction<'_>,
    request: &RemoteTermination<'_>,
    classify: impl FnOnce(&TerminationRun<'_>, Option<&TerminationSession<'_>>) -> TerminationVerdict,
    publish_tail: impl FnOnce(Uuid),
) -> Result<Admission, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, child_session_id, task_id, provider, model, agent_name, pid,
                    started_at, timeout_seconds, turns_used, tool_calls_count, resume_metadata_json,
                    pending_terminal_action, pending_terminal_reason, termination_requested_at,
                    result, capture_id, capture_revision,
                    CASE WHEN resume_metadata_json -> 'remote_node_termination_binding' -> 'requested_at'
                              = to_jsonb(EXTRACT(EPOCH FROM termination_requested_at))
                         THEN resume_metadata_json -> 'remote_node_termination_binding' -> 'attempt'
                    END AS remote_binding
             FROM agent_runs WHERE id = $1 AND machine_id = $2 FOR UPDATE",
            &[&request.run_id, &request.machine_id],
        )
        .await?
    else {
        return Ok(Admission::Refused(NotFound));
    };
    if !matches!(row.get::<_, &str>("status"), "pending" | "running") {
        return Ok(Admission::Refused(DoNothing));
    }
    let metadata: Option<Value> = row.get("resume_metadata_json");
    let task: Option<Uuid> = row.get("task_id");
    if request.terminal.is_none()
        || resume_in_progress(metadata.as_ref())
        || task_closed(tx, task, metadata.as_ref()).await?
    {
        return Ok(Admission::Refused(Retry));
    }
    let Some(terminal_id) = row.get::<_, Option<Uuid>>("terminal_id") else {
        return Ok(Admission::Refused(Retry));
    };
    let Some(terminal) = get_for_update(tx, terminal_id).await? else {
        return Ok(Admission::Refused(Retry));
    };
    if terminal.machine_id != request.machine_id || terminal.agent_run_id != Some(request.run_id) {
        return Ok(Admission::Refused(Retry));
    }
    let child = row.get("child_session_id");
    let mut requested_at: Option<DateTime<Utc>> = row.get("termination_requested_at");
    let binding = json!({"id":terminal.id, "generation":terminal.attempt_generation, "epoch":terminal.host_epoch});
    let pending: Option<&str> = row.get("pending_terminal_action");
    let pending_reason: Option<String> = row.get("pending_terminal_reason");
    let (action, reason, state) = if let (Some(pending), Some(reason)) = (pending, pending_reason) {
        let action = match pending {
            "complete" => TerminalAction::Complete,
            "fail" => TerminalAction::Fail,
            "timeout" => TerminalAction::Timeout,
            "cancel" => TerminalAction::Cancel,
            _ => {
                return Err(RunReadError::Decode {
                    column: "pending_terminal_action",
                });
            }
        };
        // A legacy intent has only the run binding and request time. Never adopt a
        // terminal attempt that started after that intent.
        if row
            .get::<_, Option<Value>>("remote_binding")
            .as_ref()
            .is_some_and(|stored| stored != &binding)
            || requested_at.is_none_or(|time| terminal.attempt_started_at > time)
        {
            return Ok(Admission::Refused(Retry));
        }
        (
            action,
            Some(reason),
            CaptureState {
                result: row.get("result"),
                capture_id: row.get("capture_id"),
                capture_revision: row.get("capture_revision"),
            },
        )
    } else {
        if !matches!(terminal.state, State::Pending | State::Live) {
            return Ok(Admission::Refused(Retry));
        }
        let session = load_session(tx, child, request.machine_id).await?;
        let terminal_text = terminal_id.to_string();
        let verdict = classify(
            &run_facts(&row, request.run_id, &terminal_text),
            session.as_ref().map(session_facts).as_ref(),
        );
        let (action, reason) = match verdict {
            TerminationVerdict::Retry => return Ok(Admission::Refused(Retry)),
            TerminationVerdict::DoNothing => return Ok(Admission::Refused(DoNothing)),
            TerminationVerdict::End { action, reason } => (action, reason),
        };
        if let (Some(task), Some(checkpoint)) = (task, request.checkpoint.as_ref()) {
            record_checkpoint(tx, request.run_id, task, child, checkpoint).await?;
        }
        let intent = TerminationIntent {
            run_id: request.run_id,
            action,
            reason: Some(&reason),
            result_prefix: None,
        };
        let IntentOutcome::Recorded(state) = store_intent(tx, &intent).await? else {
            return Ok(Admission::Refused(Retry));
        };
        requested_at = tx
                .query_one(
                    "UPDATE agent_runs
             SET resume_metadata_json = COALESCE(resume_metadata_json, '{}'::jsonb)
                    || jsonb_build_object('remote_node_termination_binding', jsonb_build_object(
                        'attempt', $2::jsonb, 'requested_at', EXTRACT(EPOCH FROM termination_requested_at)))
             WHERE id = $1 RETURNING termination_requested_at",
                    &[&request.run_id, &binding],
                )
                .await?
                .get(0);
        // Publish before releasing the run lock so a replay cannot overtake the pane write.
        publish_tail(terminal_id);
        (action, Some(reason), state)
    };
    Ok(Admission::Recorded(Box::new(Recorded {
        state,
        admitted: Admitted {
            terminal_id: Some(terminal_id),
            started_at: row.get("started_at"),
            child_session: Some(child),
            requested_at: Some(requested_at.map(SystemTime::from)),
            terminal_attempt: None,
        },
        terminal: TerminalIncarnation::from(&terminal),
        action,
        reason,
        counters: [
            row.get::<_, Option<i32>>("tool_calls_count")
                .unwrap_or_default(),
            row.get::<_, Option<i32>>("turns_used").unwrap_or_default(),
        ],
    })))
}

pub fn resume_in_progress(metadata: Option<&Value>) -> bool {
    metadata.is_some_and(|metadata| {
        metadata
            .get("reconciliation_pending")
            .and_then(Value::as_bool)
            == Some(true)
            || matches!(
                metadata
                    .get("daemon_stop_resume_phase")
                    .and_then(Value::as_str),
                Some("prepared" | "launch_requested" | "runtime_persisted")
            )
    })
}

async fn task_closed(
    tx: &Transaction<'_>,
    task: Option<Uuid>,
    metadata: Option<&Value>,
) -> Result<bool, RunReadError> {
    if metadata
        .and_then(|value| value.get("execution_mode"))
        .and_then(Value::as_str)
        == Some("interactive")
    {
        return Ok(false);
    }
    let Some(task) = task else {
        return Ok(false);
    };
    Ok(tx
        .query_opt(
            "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1",
            &[&task],
        )
        .await?
        .is_some_and(|row| row.get(0)))
}

async fn load_session(
    tx: &Transaction<'_>,
    id: Option<Uuid>,
    machine: Uuid,
) -> Result<Option<Row>, RunReadError> {
    let Some(id) = id else {
        return Ok(None);
    };
    Ok(tx
        .query_opt(
            "SELECT id, external_id, created_at, updated_at, last_activity, context_injected,
                message_count, turn_count, tool_call_count, transcript_path, transcript_processed
         FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
            &[&id, &machine],
        )
        .await?)
}

fn run_facts<'a>(row: &'a Row, id: Uuid, terminal: &'a str) -> TerminationRun<'a> {
    TerminationRun {
        id,
        provider: row.get("provider"),
        model: row.get("model"),
        agent_name: row.get("agent_name"),
        child_session_id: row.get("child_session_id"),
        terminal_id: Some(terminal),
        pid: row.get::<_, Option<i32>>("pid").map(i64::from),
        started_at: row.get("started_at"),
        timeout_seconds: row.get::<_, Option<f32>>("timeout_seconds").map(f64::from),
        turns_used: i64::from(row.get::<_, Option<i32>>("turns_used").unwrap_or_default()),
        tool_calls_count: i64::from(
            row.get::<_, Option<i32>>("tool_calls_count")
                .unwrap_or_default(),
        ),
    }
}

fn session_facts(row: &Row) -> TerminationSession<'_> {
    TerminationSession {
        id: row.get("id"),
        external_id: row.get("external_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        last_activity: row.get("last_activity"),
        context_injected: row
            .get::<_, Option<bool>>("context_injected")
            .unwrap_or_default(),
        message_count: row
            .get::<_, Option<i32>>("message_count")
            .unwrap_or_default(),
        turn_count: row.get::<_, Option<i32>>("turn_count").unwrap_or_default(),
        tool_call_count: row
            .get::<_, Option<i32>>("tool_call_count")
            .unwrap_or_default(),
        transcript_path: row.get("transcript_path"),
        transcript_processed: row
            .get::<_, Option<bool>>("transcript_processed")
            .unwrap_or_default(),
    }
}

async fn record_checkpoint(
    tx: &Transaction<'_>,
    run: Uuid,
    task: Uuid,
    session: Option<Uuid>,
    checkpoint: &RemoteCheckpoint<'_>,
) -> Result<(), RunReadError> {
    let id = Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("{run}:{}", checkpoint.commit_sha).as_bytes(),
    );
    insert_checkpoint(tx, id, run, task, session, checkpoint).await?;
    Ok(())
}

async fn insert_checkpoint(
    tx: &Transaction<'_>,
    id: Uuid,
    run: Uuid,
    task: Uuid,
    session: Option<Uuid>,
    checkpoint: &RemoteCheckpoint<'_>,
) -> Result<u64, RunReadError> {
    let files_changed =
        i32::try_from(checkpoint.files_changed).map_err(|_| RunReadError::Decode {
            column: "files_changed",
        })?;
    Ok(tx.execute(
        "INSERT INTO checkpoints (id, task_id, session_id, run_id, ref_name, commit_sha, parent_sha, files_changed, message)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT ON CONSTRAINT checkpoints_pkey DO NOTHING",
        &[&id, &task, &session, &run, &checkpoint.ref_name, &checkpoint.commit_sha, &checkpoint.parent_sha, &files_changed, &checkpoint.message],
    ).await?)
}
