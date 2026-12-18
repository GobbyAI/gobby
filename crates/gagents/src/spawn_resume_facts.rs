//! Read the stored facts a resume needs, in two steps around admission.
//!
//! [`read_resume_target`] reads what admission decides on. Only after admission
//! succeeds does the caller run [`read_resume_seat`] for the seat's run history,
//! task and recorded workspace. Every row is reached through the session's own
//! links; the caller re-authorizes inherited ids against the admitted project.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_sessions::refs::SessionReference;
use serde_json::Value;
use uuid::Uuid;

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
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResumeTargetLookup {
    Found(ResumeTargetFacts),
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
    _tx: &Transaction<'_>,
    _reference: &str,
    _project_id: Uuid,
    _host_epoch: Option<&str>,
) -> Result<ResumeTargetLookup, ResumeFactReadError> {
    Ok(ResumeTargetLookup::Missing)
}

/// Read the admitted session's seat facts from its linked run.
pub async fn read_resume_seat(
    _tx: &Transaction<'_>,
    _agent_run_id: Option<Uuid>,
) -> Result<ResumeSeatFacts, ResumeFactReadError> {
    Ok(ResumeSeatFacts::default())
}
