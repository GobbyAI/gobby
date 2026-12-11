//! Project resolution from admitted machine and owning row reads.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{engine::driver::PassProject, event::HookEvent};

use super::DispatchError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectSession {
    pub machine_id: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectCheckout {
    pub root_path: String,
    pub project_id: String,
}

/// The owner supplies rows or a typed failure; these reads do not grant authority.
pub trait ProjectReads: Send + Sync {
    fn by_session_id<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn cached_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn active_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn recover_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>>;
    fn checkouts<'a>(
        &'a self,
        machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>>;
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>>;
    fn local_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectSource {
    Explicit,
    PlatformSession,
    TerminalContext,
    ExistingSession,
    CurrentContext,
    Cwd,
    Skipped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectResolution {
    pub project: PassProject,
    pub source: ProjectSource,
}

pub fn resolve_project<'a>(
    _event: &'a mut HookEvent,
    _scope: EpochScope,
    _hub_machine: &'a str,
    _reads: &'a dyn ProjectReads,
) -> BoxFut<'a, Result<ProjectResolution, DispatchError>> {
    Box::pin(async { Err(DispatchError::SeamUnavailable) })
}
