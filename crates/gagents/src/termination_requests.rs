//! The checks `stop_agent` and `kill_agent` make before anything is cancelled or
//! signalled, ported from `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py`.
//! Dormant: no production caller yet.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_ref::python_uuid;
use gobby_sessions::refs::resolve_session_ref;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::messaging::admission::DefinitionSource;
use crate::runs::store::HubRuns;
use crate::runs::{AgentRunRow, RunReadError, RunRowRead};
use crate::termination_authority::{caller_may_terminate, not_owned_refusal};

/// A request's outcome: what it admits, or the tool's refusal. `Err` is a failed lookup.
/// Only an admitted request may cancel or signal.
pub type Checked<T> = Result<Result<T, Value>, RunReadError>;

/// The signals `kill_agent` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSignal {
    Term,
    Kill,
    Int,
    Hup,
    Quit,
}

impl KillSignal {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "TERM" => Self::Term,
            "KILL" => Self::Kill,
            "INT" => Self::Int,
            "HUP" => Self::Hup,
            "QUIT" => Self::Quit,
            _ => return None,
        })
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Term => "TERM",
            Self::Kill => "KILL",
            Self::Int => "INT",
            Self::Hup => "HUP",
            Self::Quit => "QUIT",
        }
    }
}

/// The status a killed run ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillStatus {
    Success,
    Cancelled,
    Error,
}

impl KillStatus {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "success" => Self::Success,
            "cancelled" => Self::Cancelled,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

/// The `kill_agent` arguments that decide whether and how a run is killed.
#[derive(Debug, Clone, Copy)]
pub struct KillRequest<'a> {
    pub run_id: Option<&'a str>,
    /// Ignored when `run_id` is given. Absent or empty means the caller's own session.
    pub session_id: Option<&'a str>,
    pub signal: &'a str,
    /// Sends KILL whatever `signal` says.
    pub force: bool,
    pub status: Option<&'a str>,
}

/// A kill the caller may carry out.
#[derive(Debug)]
pub struct AdmittedKill {
    pub run: AgentRunRow,
    pub signal: KillSignal,
    pub status: KillStatus,
}

/// Check a `stop_agent` request. `None` is a run that does not exist, which the stop
/// itself answers.
///
/// `caller` follows [`crate::termination_authority::caller_may_terminate`]: the request
/// boundary must refuse an unestablished caller before passing `None`.
pub async fn check_stop(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    run_id: &str,
) -> Checked<Option<AgentRunRow>> {
    let Some(run) = pool
        .read_snapshot(async |tx| run_by_id(tx, run_id).await)
        .await?
    else {
        return Ok(Ok(None));
    };
    if !owns(pool, definitions, caller, &run).await? {
        return Ok(Err(not_owned_refusal(run_id)));
    }
    Ok(Ok(Some(run)))
}

/// Check a `kill_agent` request. `project` scopes a `#N` session reference; `caller`
/// follows [`check_stop`].
pub async fn check_kill(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    project: Option<Uuid>,
    request: KillRequest<'_>,
) -> Checked<AdmittedKill> {
    let status = match request.status {
        None => None,
        Some(name) => match KillStatus::parse(name) {
            Some(status) => Some(status),
            None => {
                return Ok(Err(refused(&format!(
                    "Invalid status '{name}'. Allowed: cancelled, error, success"
                ))));
            }
        },
    };
    let signal = if request.force {
        KillSignal::Kill
    } else {
        let name = request.signal.to_uppercase();
        match KillSignal::parse(&name) {
            Some(signal) => signal,
            None => {
                return Ok(Err(refused(&format!(
                    "Invalid signal '{name}'. Allowed: HUP, INT, KILL, QUIT, TERM"
                ))));
            }
        }
    };

    let found = if let Some(run_id) = request.run_id {
        pool.read_snapshot(async |tx| run_by_id(tx, run_id).await)
            .await?
            .ok_or_else(|| format!("Agent run {run_id} not found"))
    } else {
        let reference = request
            .session_id
            .filter(|reference| !reference.is_empty())
            .map(str::to_owned)
            .or_else(|| caller.map(|caller| caller.to_string()));
        let Some(reference) = reference else {
            return Ok(Err(refused(
                "Either run_id or session_id required (or active context)",
            )));
        };
        pool.read_snapshot(async |tx| run_by_session(tx, &reference, project).await)
            .await?
    };
    let run = match found {
        Ok(run) => run,
        Err(error) => return Ok(Err(refused(&error))),
    };

    if !owns(pool, definitions, caller, &run).await? {
        let run_id = request
            .run_id
            .map_or_else(|| run.id.to_string(), str::to_owned);
        return Ok(Err(not_owned_refusal(&run_id)));
    }
    let own_session = caller.is_some() && caller == run.child_session_id;
    if status == Some(KillStatus::Success) && !own_session {
        return Ok(Err(refused(
            "status='success' is only allowed for self-termination",
        )));
    }
    let status = status.unwrap_or(if own_session {
        KillStatus::Success
    } else {
        KillStatus::Cancelled
    });
    Ok(Ok(AdmittedKill {
        run,
        signal,
        status,
    }))
}

async fn owns(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    run: &AgentRunRow,
) -> Result<bool, RunReadError> {
    Ok(caller_may_terminate(
        pool,
        definitions,
        caller,
        run.parent_session_id,
        run.child_session_id,
    )
    .await?)
}

/// The run `run_id` names. Text Python does not read as a UUID names none.
async fn run_by_id(
    tx: &Transaction<'_>,
    run_id: &str,
) -> Result<Option<AgentRunRow>, RunReadError> {
    let Some(id) = python_uuid(run_id).and_then(|id| Uuid::parse_str(&id).ok()) else {
        return Ok(None);
    };
    HubRuns.run_row(tx, id).await
}

/// The newest active run of the session `reference` names, else its newest run. The inner
/// `Err` is Python's error text.
async fn run_by_session(
    tx: &Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Result<AgentRunRow, String>, RunReadError> {
    let session = match resolve_session_ref(tx, reference, project)
        .await?
        .or_python_error(reference, project)
    {
        Ok(session) => session,
        Err(error) => return Ok(Err(error)),
    };
    let id = tx
        .query_opt(
            "SELECT id FROM agent_runs WHERE child_session_id = $1
             ORDER BY (status IN ('queued', 'running', 'pending')) DESC, created_at DESC
             LIMIT 1",
            &[&session],
        )
        .await?
        .map(|row| row.try_get::<_, Uuid>(0))
        .transpose()
        .map_err(|_| RunReadError::Decode { column: "id" })?;
    let run = match id {
        Some(id) => HubRuns.run_row(tx, id).await?,
        None => None,
    };
    Ok(run.ok_or_else(|| format!("No agent found for session {reference}")))
}

fn refused(error: &str) -> Value {
    json!({"success": false, "error": error})
}
