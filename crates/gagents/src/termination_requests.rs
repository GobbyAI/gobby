//! The checks `stop_agent` and `kill_agent` make before anything is cancelled or
//! signalled, ported from `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py`.
//! Dormant: no production caller yet.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use crate::messaging::admission::DefinitionSource;
use crate::runs::{AgentRunRow, RunReadError};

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

/// The status a killed run ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillStatus {
    Success,
    Cancelled,
    Error,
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
    let _ = (pool, definitions, caller, run_id);
    Err(unported())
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
    let _ = (pool, definitions, caller, project, request);
    Err(unported())
}

fn unported() -> RunReadError {
    DomainError::new(
        DomainErrorClass::Internal,
        "termination request checks are not ported",
    )
    .into()
}
