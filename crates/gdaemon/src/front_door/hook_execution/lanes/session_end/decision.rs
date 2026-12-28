//! Whether an ended run completed or failed. A row that cannot be read is an error, which ends
//! no run, so it is never recorded as a completion.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use gobby_agents::ending_violation_count;
use gobby_agents::session_end_decision::{
    ClosedTask, IncompleteStep, ResultSources, SessionEndFacts, decide_session_end,
};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::stop::count_active_waits;
use gobby_sessions::transcript_service::{TranscriptHost, activity_counts};
use gobby_terminals::SpawnOwners;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::incomplete_step::{IncompleteStepWorkflow, incomplete_step};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use serde_json::{Map, Value};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::hook_handlers::composer::end_ports::{EndDecision, EndDecisionError};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

/// Where the facts outside the hub come from.
pub(super) struct FactSources<'a, S> {
    pub(super) pool: &'a Pool,
    pub(super) home: &'a Path,
    pub(super) transcripts: &'a TranscriptHost,
    pub(super) config: &'a ConfigEpoch,
    pub(super) spawns: &'a S,
    pub(super) tool_classes: &'a ToolClassPolicy,
    /// When a queued end stops waiting for the transcript's count.
    pub(super) cutoff: Option<Instant>,
}

/// Python's bound on counting the transcript (`session_coordinator.py:603`).
const TRANSCRIPT_WAIT: Duration = Duration::from_secs(5);

/// Read after the stats flush, so the session's text and counters are the last ones.
const FACTS: &str = "SELECT s.summary_markdown, s.last_assistant_content,
        (SELECT m.content FROM inter_session_messages AS m WHERE m.from_session = s.id
         ORDER BY m.sent_at DESC, m.id DESC LIMIT 1) AS message,
        COALESCE(r.tool_calls_count, 0)::bigint AS run_tools,
        COALESCE(r.turns_used, 0)::bigint AS run_turns,
        COALESCE(s.tool_call_count, 0)::bigint AS session_tools,
        COALESCE(s.turn_count, 0)::bigint AS session_turns,
        r.terminal_id, r.resume_metadata_json, v.variables,
        t.id::text AS task_id, t.seq_num::bigint AS task_seq, t.closed_at, t.closed_commit_sha
    FROM sessions AS s
    JOIN agent_runs AS r ON r.id = s.agent_run_id AND r.machine_id = s.machine_id
    LEFT JOIN session_variables AS v ON v.session_id = s.id
    LEFT JOIN tasks AS t ON t.id = r.task_id AND t.closed_at IS NOT NULL
        AND t.project_id = s.project_id
    WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3 AND r.id = $4";

pub(super) async fn decide<S: SpawnOwners>(
    sources: FactSources<'_, S>,
    owner: WakeBinding<'_>,
    run_id: Uuid,
    attested_turns: u32,
) -> anyhow::Result<EndDecision> {
    let row = sources
        .pool
        .get()
        .await?
        .query_opt(
            FACTS,
            &[
                &owner.session,
                &owner.scope.machine_id,
                &owner.scope.project_id,
                &run_id,
            ],
        )
        .await?
        .context("the run is outside the admitted scope")?;
    let closed_at: Option<DateTime<Utc>> = row.try_get("closed_at")?;
    let task_id: Option<&str> = row.try_get("task_id")?;
    let closed_task = match (task_id, closed_at) {
        (Some(id), Some(closed_at)) => Some(ClosedTask {
            id,
            seq_num: row.try_get("task_seq")?,
            closed_at,
            closed_commit_sha: row.try_get("closed_commit_sha")?,
        }),
        _ => None,
    };
    // A closed task settles the run as complete whatever its step, as in Python.
    let step = if closed_task.is_some() {
        None
    } else {
        unfinished_step(&sources, owner.session, &row).await?
    };
    let run_counters = [row.try_get("run_tools")?, row.try_get("run_turns")?];
    let session_counters = [row.try_get("session_tools")?, row.try_get("session_turns")?];
    // The transcript can only raise the counters. Without it a run whose rows show no activity
    // fails, as in Python, so one that cannot be read never completes a run. A count that the
    // replay's own cutoff ended says nothing about the activity.
    let counts = activity_counts(sources.transcripts, Some(sources.config), owner.session);
    let left = sources
        .cutoff
        .map(|cutoff| cutoff.saturating_duration_since(Instant::now()))
        .filter(|left| *left < TRANSCRIPT_WAIT);
    let counted = tokio::time::timeout(left.unwrap_or(TRANSCRIPT_WAIT), counts).await;
    let transcript_cut = left.is_some() && counted.is_err();
    let transcript_counters = match counted {
        Ok(Ok(counts)) => counts,
        Ok(Err(_)) | Err(_) => {
            tracing::warn!(session = %owner.session, "SessionEnd could not count the transcript");
            None
        }
    };
    let decision = decide_session_end(&SessionEndFacts {
        session: ResultSources {
            summary_markdown: row.try_get("summary_markdown")?,
            last_assistant_content: row.try_get("last_assistant_content")?,
        },
        message_fallback: row.try_get("message")?,
        refreshed: None,
        run_counters,
        session_counters,
        transcript_counters,
        transcript_cut,
        attested_turns,
        closed_task,
        incomplete_step: step.as_ref().map(|step| IncompleteStep {
            workflow_name: &step.workflow_name,
            current_step: step.current_step.as_deref(),
            exit_condition: step.exit_condition.as_deref(),
            eval_error: step.eval_error.as_deref(),
        }),
    });

    let sandbox = object(row.try_get("resume_metadata_json")?).remove("sandbox");
    let home = sources.home.to_path_buf();
    let sandbox_violations =
        tokio::task::spawn_blocking(move || ending_violation_count(&home, sandbox.as_ref()))
            .await?;
    let held_terminals = match row.try_get::<_, Option<Uuid>>("terminal_id")? {
        Some(terminal) => sources
            .spawns
            .terminal_spawns_in_doubt(&[terminal])
            .await
            .map_err(|_| anyhow::anyhow!("the terminal's spawn could not be checked"))?,
        None => Vec::new(),
    };
    Ok(EndDecision {
        decision,
        sandbox_violations,
        held_terminals,
    })
}

/// None while the session holds an active coordination wait: yielding the turn is how a wait is
/// served, so its step is unfinished on purpose.
async fn unfinished_step<S: SpawnOwners>(
    sources: &FactSources<'_, S>,
    session: Uuid,
    row: &Row,
) -> anyhow::Result<Option<IncompleteStepWorkflow>> {
    let waits = {
        let client = sources.pool.get().await?;
        count_active_waits(&client, session).await?
    };
    if waits > 0 {
        return Ok(None);
    }
    let variables = object(row.try_get("variables")?);
    sources
        .pool
        .transaction(None, async |txn| {
            incomplete_step(txn, session, &variables, sources.tool_classes)
                .await
                .map_err(|error| match error {
                    DriverError::InputUnavailable => EndDecisionError::InvalidStepSnapshot.into(),
                    _ => anyhow::anyhow!("the step workflow could not be read"),
                })
        })
        .await
}

/// A stored object, or the JSON text of one. Anything else holds nothing.
fn object(stored: Option<Value>) -> Map<String, Value> {
    let stored = match stored {
        Some(Value::String(text)) => serde_json::from_str(&text).ok(),
        stored => stored,
    };
    match stored {
        Some(Value::Object(fields)) => fields,
        _ => Map::new(),
    }
}
