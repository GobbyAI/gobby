use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookResponse};

use super::admission::StartMode;
use super::materialize::{LifecycleRow, LifecycleScope, MaterializedStart};

pub mod context_variables;
pub mod startup_claim;

type StartEffect<'a, T = ()> = BoxFut<'a, Result<T, HandlerError>>;

#[derive(Debug, Eq, PartialEq)]
pub struct StartupClaim {
    pub generation: i32,
    pub owner: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextMode {
    Live,
    Full { commit: Option<StartupClaim> },
}

pub struct StartupContext {
    pub session_ref: Option<String>,
    pub mode: ContextMode,
    pub parts: Vec<(String, String)>,
}

pub trait SessionStartResponsePorts: Sync {
    fn context<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        mode: &'a StartMode,
        pre_created: bool,
    ) -> StartEffect<'a, StartupContext>;

    fn stamp_compact_notification<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a>;

    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a>;

    fn before_response<'a>(&'a self, row: Option<&'a LifecycleRow>) -> StartEffect<'a>;

    fn commit_context<'a>(
        &'a self,
        row: &'a LifecycleRow,
        claim: &'a StartupClaim,
    ) -> StartEffect<'a>;

    fn observe_model<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a LifecycleRow>,
    ) -> StartEffect<'a>;

    fn broadcast<'a>(&'a self, event: &'a HookEvent, response: &'a HookResponse)
    -> StartEffect<'a>;
}

pub async fn session_start(
    _event: &mut HookEvent,
    _scope: &LifecycleScope,
    _start: MaterializedStart,
    _ports: &impl SessionStartResponsePorts,
) -> Result<HookResponse, HandlerError> {
    Err(HandlerError::SeamUnavailable {
        message: "native SessionStart response unavailable".into(),
    })
}

#[cfg(test)]
#[path = "response/tests.rs"]
mod tests;
