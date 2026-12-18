//! Read the stored facts a resume needs, in two steps around admission.
//!
//! [`read_resume_target`] reads what admission decides on. Only after admission
//! succeeds does the caller run [`read_resume_seat`] for the seat's run history,
//! task and recorded workspace. Every row is reached through the session's own
//! links; the caller re-authorizes inherited ids against the admitted project.

use std::collections::HashSet;
use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::variables::stored_or_default;
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

const RESUME_CHAIN_LIMIT: usize = 32;

/// The session a resume reference names, as stored.
#[derive(Debug, PartialEq, Eq)]
pub struct ResumeTargetFacts {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub provider: String,
    pub session_status: Option<String>,
    pub provider_thread: String,
    /// The layered `_agent_type` value, unconverted.
    pub stored_definition: Option<Value>,
    /// Read only for a turn-ended status (paused, idle, waiting); false otherwise.
    pub live_pane: bool,
    pub agent_run_id: Option<Uuid>,
    pub linked_run_status: Option<String>,
    /// The session's stored workspace path, for the checkout fallback.
    pub workspace_path: Option<String>,
    /// The session's saved launch model and effort, the resume defaults.
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResumeTargetLookup {
    Found(Box<ResumeTargetFacts>),
    /// The reference resolved to no single session.
    Unresolved(SessionReference),
    /// The reference resolved, but the session row is gone.
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatRun {
    pub id: String,
    pub agent_name: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatPane {
    pub id: String,
    pub tab_id: String,
    pub label: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatTab {
    pub id: String,
    pub title: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumeSeatWorkspace {
    pub id: String,
    /// Storage order: position, then ref.
    pub tabs: Vec<ResumeSeatTab>,
    /// Storage order: tab position, tab ref, then pane ref.
    pub panes: Vec<ResumeSeatPane>,
}

/// The admitted seat's last run and what it recorded.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResumeSeatFacts {
    pub latest_run_id: Option<String>,
    /// The latest run first, then its resume predecessors up to the first recorded
    /// placement, at most 32 runs and never one twice.
    pub runs: Vec<ResumeSeatRun>,
    pub own_pane: Option<ResumeSeatPane>,
    /// Read only without an own pane, for a placement with a string title and
    /// a string workspace id.
    pub workspace: Option<ResumeSeatWorkspace>,
    pub task_id: Option<String>,
    /// The run's task exists, is open and is not escalated.
    pub task_actionable: bool,
    pub worktree_id: Option<String>,
    pub clone_id: Option<String>,
}

#[derive(Debug)]
pub enum ResumeFactReadError {
    Query(TransactionError),
    Variables(SessionVariableError),
    /// A stored id that should name a row is not a UUID.
    MalformedId(&'static str),
}

impl fmt::Display for ResumeFactReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Query(error) => write!(formatter, "resume fact read failed: {error}"),
            Self::Variables(error) => write!(formatter, "resume definition read failed: {error}"),
            Self::MalformedId(field) => write!(formatter, "resume {field} is not a UUID"),
        }
    }
}

impl Error for ResumeFactReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Query(error) => Some(error),
            Self::Variables(error) => Some(error),
            Self::MalformedId(_) => None,
        }
    }
}

/// Resolve `reference` in `project_id` and read the facts admission decides on.
/// `host_epoch` is the running host's epoch, when known.
pub async fn read_resume_target(
    tx: &Transaction<'_>,
    reference: &str,
    project_id: Uuid,
    host_epoch: Option<&str>,
) -> Result<ResumeTargetLookup, ResumeFactReadError> {
    let session_id = match resolve_session_ref(tx, reference, Some(project_id)).await? {
        SessionReference::Found(id) => id,
        other => return Ok(ResumeTargetLookup::Unresolved(other)),
    };
    let Some(session) = session_rows(
        tx,
        SessionSelector::SessionIds(&[session_id]),
        RowLock::None,
    )
    .await?
    .into_iter()
    .next() else {
        return Ok(ResumeTargetLookup::Missing);
    };
    // Python asks about panes only for a seat whose turn ended.
    let live_pane = match session.status.as_deref() {
        Some("paused" | "idle" | "waiting") => tx
            .query_opt(
                "SELECT 1 FROM terminals
                 WHERE session_id = $1 AND state IN ('pending', 'live')
                   AND ($2::text IS NULL OR host_epoch = $2)
                 LIMIT 1",
                &[&session.id, &host_epoch],
            )
            .await?
            .is_some(),
        _ => false,
    };
    let linked_run_status = match session.agent_run_id {
        Some(run) => tx
            .query_opt("SELECT status FROM agent_runs WHERE id = $1", &[&run])
            .await?
            .map(|row| row.try_get(0))
            .transpose()
            .map_err(TransactionError::from)?,
        None => None,
    };
    let stored_definition = stored_or_default(tx, session.id, "_agent_type")
        .await
        .map_err(ResumeFactReadError::Variables)?;
    Ok(ResumeTargetLookup::Found(Box::new(ResumeTargetFacts {
        session_id: session.id,
        project_id: session.project_id,
        provider: session.source,
        session_status: session.status,
        provider_thread: session.external_id,
        stored_definition,
        live_pane,
        agent_run_id: session.agent_run_id,
        linked_run_status,
        workspace_path: session.workspace_path,
        model: session.model,
        reasoning_effort: session.reasoning_effort,
    })))
}

/// Read the admitted session's seat facts from its linked run.
pub async fn read_resume_seat(
    tx: &Transaction<'_>,
    agent_run_id: Option<Uuid>,
) -> Result<ResumeSeatFacts, ResumeFactReadError> {
    let Some(latest) = agent_run_id else {
        return Ok(ResumeSeatFacts::default());
    };
    let Some(row) = run_row(tx, latest).await? else {
        return Ok(ResumeSeatFacts::default());
    };
    let column = |index| {
        row.try_get::<_, Option<Uuid>>(index)
            .map_err(TransactionError::from)
    };
    let (terminal_id, task_id) = (column(2)?, column(3)?);
    let (worktree_id, clone_id) = (column(4)?, column(5)?);
    let runs = resume_chain(tx, latest, seat_run(latest, &row)?).await?;
    let own_pane = match terminal_id {
        Some(terminal) => tx
            .query_opt(
                "SELECT id, tab_id, label FROM workspace_panes WHERE terminal_id = $1",
                &[&terminal],
            )
            .await?
            .map(|row| seat_pane(&row))
            .transpose()?,
        None => None,
    };
    // Python reads the recorded workspace only when the run's own pane is gone.
    let workspace = if own_pane.is_some() {
        None
    } else if let Some(workspace) = recorded_workspace(&runs)? {
        Some(workspace_rows(tx, workspace).await?)
    } else {
        None
    };
    let task_actionable = match task_id {
        Some(task) => tx
            .query_opt(
                "SELECT 1 FROM tasks WHERE id = $1 AND closed_at IS NULL
                   AND is_escalated IS NOT TRUE AND escalated_at IS NULL",
                &[&task],
            )
            .await?
            .is_some(),
        None => false,
    };
    Ok(ResumeSeatFacts {
        latest_run_id: Some(latest.to_string()),
        runs,
        own_pane,
        workspace,
        task_id: task_id.map(|id| id.to_string()),
        task_actionable,
        worktree_id: worktree_id.map(|id| id.to_string()),
        clone_id: clone_id.map(|id| id.to_string()),
    })
}

impl From<TransactionError> for ResumeFactReadError {
    fn from(error: TransactionError) -> Self {
        Self::Query(error)
    }
}

async fn run_row(tx: &Transaction<'_>, run: Uuid) -> Result<Option<Row>, TransactionError> {
    tx.query_opt(
        "SELECT agent_name, resume_metadata_json, terminal_id, task_id, worktree_id, clone_id
         FROM agent_runs WHERE id = $1",
        &[&run],
    )
    .await
}

fn seat_run(id: Uuid, row: &Row) -> Result<ResumeSeatRun, TransactionError> {
    Ok(ResumeSeatRun {
        id: id.to_string(),
        agent_name: row.try_get(0)?,
        metadata: row
            .try_get::<_, Option<Value>>(1)?
            .and_then(metadata_object),
    })
}

/// Python's run loader keeps an object, decodes a string that encodes one, and drops the rest.
fn metadata_object(metadata: Value) -> Option<Value> {
    let metadata = match metadata {
        Value::String(text) => serde_json::from_str(&text).ok()?,
        other => other,
    };
    metadata.is_object().then_some(metadata)
}

/// The latest run, then its predecessors until the first recorded placement.
async fn resume_chain(
    tx: &Transaction<'_>,
    latest: Uuid,
    first: ResumeSeatRun,
) -> Result<Vec<ResumeSeatRun>, ResumeFactReadError> {
    let mut seen = HashSet::from([latest]);
    let mut runs = vec![first];
    while runs.len() < RESUME_CHAIN_LIMIT {
        let Some(metadata) = runs.last().and_then(|run| run.metadata.as_ref()) else {
            break;
        };
        if metadata.get("placement").is_some_and(Value::is_object) {
            break;
        }
        let Some(previous) = metadata
            .get("resume_previous_run_id")
            .and_then(Value::as_str)
        else {
            break;
        };
        let previous = Uuid::parse_str(previous.trim())
            .map_err(|_| ResumeFactReadError::MalformedId("resume_previous_run_id"))?;
        if !seen.insert(previous) {
            break;
        }
        let Some(row) = run_row(tx, previous).await? else {
            break;
        };
        runs.push(seat_run(previous, &row)?);
    }
    Ok(runs)
}

/// The workspace of the recorded placement, when the placement has a string title.
fn recorded_workspace(runs: &[ResumeSeatRun]) -> Result<Option<Uuid>, ResumeFactReadError> {
    let Some(placement) = runs
        .iter()
        .find_map(|run| run.metadata.as_ref()?.get("placement")?.as_object())
    else {
        return Ok(None);
    };
    if !placement.get("title").is_some_and(Value::is_string) {
        return Ok(None);
    }
    placement
        .get("workspace_id")
        .and_then(Value::as_str)
        .map(|id| {
            Uuid::parse_str(id.trim()).map_err(|_| ResumeFactReadError::MalformedId("workspace_id"))
        })
        .transpose()
}

async fn workspace_rows(
    tx: &Transaction<'_>,
    workspace: Uuid,
) -> Result<ResumeSeatWorkspace, ResumeFactReadError> {
    let tabs = tx
        .query(
            "SELECT id, title FROM workspace_tabs WHERE workspace_id = $1 ORDER BY position, ref",
            &[&workspace],
        )
        .await?
        .iter()
        .map(|row| {
            Ok(ResumeSeatTab {
                id: row.try_get::<_, Uuid>(0)?.to_string(),
                title: row.try_get(1)?,
            })
        })
        .collect::<Result<_, tokio_postgres::Error>>()
        .map_err(TransactionError::from)?;
    let panes = tx
        .query(
            "SELECT p.id, p.tab_id, p.label FROM workspace_panes p
             JOIN workspace_tabs t ON t.id = p.tab_id
             WHERE t.workspace_id = $1
             ORDER BY t.position, t.ref, p.ref",
            &[&workspace],
        )
        .await?
        .iter()
        .map(seat_pane)
        .collect::<Result<_, _>>()?;
    Ok(ResumeSeatWorkspace {
        id: workspace.to_string(),
        tabs,
        panes,
    })
}

fn seat_pane(row: &Row) -> Result<ResumeSeatPane, ResumeFactReadError> {
    let id = |index| {
        row.try_get::<_, Uuid>(index)
            .map(|id| id.to_string())
            .map_err(TransactionError::from)
    };
    Ok(ResumeSeatPane {
        id: id(0)?,
        tab_id: id(1)?,
        label: row.try_get(2).map_err(TransactionError::from)?,
    })
}
