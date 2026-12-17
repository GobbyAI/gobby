//! Identity and disposition of an admitted SessionStart before lifecycle effects.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartRow {
    pub id: Uuid,
    pub external_id: String,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: SessionSource,
    pub kind: StartRowKind,
    pub status: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartRowKind {
    Terminal,
    WebChat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartLookup<'a> {
    Id(Uuid),
    Exact {
        project: Uuid,
        external_id: &'a str,
        kind: StartRowKind,
    },
    AcrossProjects(&'a str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartMode {
    Startup,
    New,
    Resume,
    Clear,
    Compact,
    Other(String),
}

#[derive(Debug, Eq, PartialEq)]
pub enum StartDisposition {
    Skip,
    Refuse(String),
    Defer,
    PreCreated(StartRow),
    Materialize {
        mode: StartMode,
        row: Option<StartRow>,
        clear_owner: Option<StartRow>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClearSeat {
    pub thread_id: Option<String>,
    pub owner: Option<Uuid>,
    pub origin: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CompactMatch {
    None,
    Canonical(StartRow),
    Refuse(String),
}

pub trait StartAdmissionPorts: Sync {
    fn scope(&self) -> EpochScope;
    fn hub_machine(&self) -> Uuid;
    /// Project already resolved by admitted dispatch, if available.
    fn resolved_project(&self) -> Option<Uuid>;

    fn search_clear_seat<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>>;

    fn enrich_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        clear_seat: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, Map<String, Value>>;

    fn lookup<'a>(
        &'a self,
        event: &'a HookEvent,
        query: StartLookup<'a>,
    ) -> BoxFut<'a, Result<Option<StartRow>, HandlerError>>;

    fn bind_launch<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn resolve_project<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;

    fn match_compact<'a>(
        &'a self,
        event: &'a HookEvent,
        selected: Option<&'a StartRow>,
    ) -> BoxFut<'a, Result<CompactMatch, HandlerError>>;

    fn stop_spawned_clear<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<bool, HandlerError>>;

    fn record_deferral<'a>(
        &'a self,
        event: &'a HookEvent,
        reported: &'a StartMode,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub async fn admit_session_start(
    _event: &mut HookEvent,
    _ports: &impl StartAdmissionPorts,
) -> Result<StartDisposition, HandlerError> {
    Err(super::super::unavailable(HookEventType::SessionStart))
}

#[cfg(test)]
#[path = "admission/tests.rs"]
mod tests;
