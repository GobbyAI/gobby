//! Hook project resolution, in the order of Python's `resolve_hook_project_context`.
//!
//! The admitted delivery's machine binds every step: a node payload never names the
//! project or the machine a session row must belong to.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use crate::project_checkouts::CheckoutRow;

/// The parts of a session row resolution reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedRow {
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
}

/// Which step chose the project; Python's `HookProjectResolution.source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectSource {
    Explicit,
    PlatformSession,
    TerminalContext,
    ExistingSession,
    ContractProbe,
    CurrentContext,
    Cwd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Project { id: String, source: ProjectSource },
    Skipped { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectError {
    /// No checkout row of the node's machine encloses the cwd.
    NoCheckoutRow { machine: Uuid },
    /// A hub read failed; resolution fails closed.
    ReadUnavailable(String),
    /// The hub cwd has no project metadata.
    NoProjectJson(String),
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// The hub reads resolution needs. Session lookups answer `None` on a failed read,
/// as Python's do; the checkout read and the cwd read fail closed.
pub trait HookProjectReads: Sync {
    /// A session row by Gobby session id.
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>>;
    /// The cached row for a CLI session id and source.
    fn cached_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// The active row for a CLI session id and source.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// The recovered row for a CLI session id across projects.
    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>>;
    /// Every checkout root `machine` registered, ordered by root path.
    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>>;
    /// The daemon's own current project, for an unusable hub cwd.
    fn current_context(&self) -> Option<String>;
    /// The project a hub cwd's metadata names.
    fn cwd_project(&self, cwd: &str) -> Result<String, ProjectError>;
}

/// Resolve the project of an admitted hook event and write it onto the event.
pub async fn resolve_hook_project(
    event: &mut HookEvent,
    scope: EpochScope,
    hub_machine: &str,
    reads: &dyn HookProjectReads,
) -> Result<Resolution, ProjectError> {
    let _ = (event, scope, hub_machine, reads);
    Ok(Resolution::Skipped {
        reason: "hook project resolution not ported".to_owned(),
    })
}
