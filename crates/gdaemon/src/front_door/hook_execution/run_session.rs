//! Holds a live hook of an agent run to its own run's session. The check runs before the claim
//! and before Claude's compact hold, so a refused hook writes nothing and is held nowhere.

use gobby_agents::spawned_clear::{ClearedSession, SpawnedClear, schedule_spawned_clear};
use gobby_core::admission::{AgentClaims, VerifiedSocketPeer};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::compaction::subagent_hook;
use gobby_ingress::sessions::cli_claim::ClaimRefusal;
use gobby_ingress::sessions::credential_settlement::is_session_start_hook;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::hook_rows::run_hook::{
    RunConversation, RunHook, RunRow, RunStart, VerifiedRun,
};
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::session_claim::{HookCaller, forbidden, shared_worker};
use super::unavailable;
use crate::hook_handlers::session_start::terminal_owner::LocalCliProof;
use crate::hook_inbox_drain::PROVIDER_SESSION_KEYS;

/// The conversations a run's compact start moved its row between.
pub(super) struct Moved {
    pub from: String,
    pub to: String,
    pub project: Uuid,
}

fn refuse(reason: &'static str) -> AdapterExecutionError {
    tracing::warn!(target: "gobby.hooks", "hook refused: {reason}");
    forbidden(ClaimRefusal::ClaimantMismatch)
}

pub(super) fn refuse_session() -> AdapterExecutionError {
    refuse("the run may not use that session")
}

/// Whether a CLI chooses its own conversation. Claude is started with the id of its stored row
/// (command_builder.py:90, nodes/agents/provider_command.rs:50); the builders give the others an
/// id for a resume only. An unknown CLI counts as started with its id.
fn chooses_conversation(source: &str) -> bool {
    matches!(
        SessionSource::from_wire(source),
        Some(
            SessionSource::Codex | SessionSource::Grok | SessionSource::Droid | SessionSource::Agy
        )
    )
}

/// The kernel-proven CLI behind `peer`, as a session's terminal context holds it.
async fn proven_process(peer: Option<&VerifiedSocketPeer>) -> Option<Map<String, Value>> {
    let proof = LocalCliProof::from_verified_peer(peer?).await?;
    let process = json!({
        "parent_pid": proof.pid,
        "parent_create_time": proof.birth.created_at,
    });
    process.as_object().cloned()
}

/// Admits the hook to its run's own row, or refuses it as another session's. A first hook binds
/// the row stored for the run, a proven compact moves it, and a proven clear ends the run.
pub(super) async fn admit(
    pool: &Pool,
    rows: &HookRows<'_>,
    caller: &HookCaller<'_>,
    agent: Option<&AgentClaims>,
    header: Option<&str>,
    envelope: &Envelope,
) -> Result<Option<Moved>, AdapterExecutionError> {
    let input = &envelope.input_data;
    let mut named = PROVIDER_SESSION_KEYS
        .iter()
        .filter_map(|key| input.get(key)?.as_str())
        .filter(|id| !id.is_empty());
    let conversation = named.next();
    let unread = || unavailable("the run's session could not be read");
    let Some((agent, run)) = agent.and_then(|agent| Some((agent, agent.agent_run_id.as_deref()?)))
    else {
        // Nobody verified the run this hook claims, so it may use no session that exists but the
        // one its header names. The claim refuses a shared worker's with its own code.
        let header = header.and_then(|id| Uuid::parse_str(id).ok());
        if caller.agent_run
            && shared_worker(caller, false).is_none()
            && let Some(conversation) = conversation
            && rows
                .another_holds(&envelope.source, conversation, header)
                .await
                .map_err(|_| unread())?
        {
            return Err(refuse_session());
        }
        return Ok(None);
    };
    let id = |value: &str| Uuid::parse_str(value).map_err(|_| refuse_session());
    let project = id(&agent.project_id)?;
    if input
        .get("project_id")
        .and_then(Value::as_str)
        .is_some_and(|named| !named.is_empty() && Uuid::parse_str(named) != Ok(project))
    {
        return Err(refuse("the run may not name that project"));
    }
    let Some(conversation) = conversation else {
        return Ok(None);
    };
    if named.any(|other| other != conversation) {
        return Err(refuse_session());
    }
    // A Claude subagent shares the seat's process and token, and is not the seat.
    let start = (is_session_start_hook(&envelope.source, &envelope.hook_type)
        && !subagent_hook(&envelope.source, input))
    .then(|| match input.get("source").and_then(Value::as_str) {
        Some("clear") => RunStart::Clear,
        Some("compact") => RunStart::Compact,
        _ => RunStart::Other,
    });
    let process = match start {
        Some(RunStart::Clear | RunStart::Compact) => proven_process(caller.peer).await,
        _ => None,
    };
    let decided = rows
        .run_row(RunHook {
            reported: RunConversation {
                by: VerifiedRun {
                    run: id(run)?,
                    token_session: id(&agent.session_id)?,
                },
                source: &envelope.source,
                conversation,
            },
            project,
            machine: id(&agent.machine_id)?,
            chooses: chooses_conversation(&envelope.source),
            start,
            process: process.as_ref(),
        })
        .await
        .map_err(|_| unread())?;
    match decided {
        RunRow::Allowed => Ok(None),
        RunRow::Moved { from } => Ok(Some(Moved {
            from,
            to: conversation.to_owned(),
            project,
        })),
        RunRow::Cleared(row) => {
            cancel(pool, &row).await?;
            Err(refuse_session())
        }
        RunRow::Refused => Err(refuse_session()),
    }
}

/// Records the cancel of the run whose seat cleared its conversation.
async fn cancel(pool: &Pool, row: &SessionRow) -> Result<(), AdapterExecutionError> {
    let cleared = ClearedSession {
        id: row.id,
        machine_id: row.machine_id,
        project_id: row.project_id,
        source: &row.source,
        external_id: &row.external_id,
        session_type: &row.session_type,
        status: row.status.as_deref(),
    };
    match schedule_spawned_clear(pool, &cleared).await {
        Ok(SpawnedClear::Scheduled { .. } | SpawnedClear::RunNotActive { .. }) => Ok(()),
        _ => Err(unavailable("the cleared run could not be cancelled")),
    }
}
