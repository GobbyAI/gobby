//! SessionStart row materialization and lifecycle before response composition.

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::admission::{StartDisposition, StartMode, StartRow};

/// The admitted target and owner proofs established by the request composer.
pub struct LifecycleScope {
    pub machine: Uuid,
    pub project: Uuid,
    pub verified_resume: Option<Uuid>,
    pub verified_compact: Option<CompactWitness>,
}

pub struct CompactWitness {
    pub session_id: Uuid,
    pub previous_external_id: String,
    pub rotated_external_id: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct LifecycleRow {
    pub identity: StartRow,
    pub parent_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub transcript_path: Option<String>,
    pub terminal_context: Option<Map<String, Value>>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum MaterializedStart {
    Skip,
    Refuse(String),
    Defer,
    WithoutRow,
    Ready {
        row: Box<LifecycleRow>,
        mode: StartMode,
        pre_created: bool,
    },
}

pub enum SessionStartWrite<'a> {
    Refresh(&'a StartRow),
    Register {
        prior: Option<&'a StartRow>,
        predecessor: Option<&'a StartRow>,
    },
    Resume(&'a StartRow),
    Compact {
        row: &'a StartRow,
        rotated_external_id: Option<&'a str>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalBinding {
    Settled,
    RetryAfterExpiry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleEffect {
    ResetFreshIdentity,
    PrepareIndex,
    SeedParentTurn,
    RetireClearPredecessor,
    BindWorkspace,
    RestoreFoundWorkGate,
    ExpireStaleTerminal,
    RecordClearSubmit,
    RegisterTranscript,
}

pub trait StartLifecyclePorts: Sync {
    fn derive_transcript<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a StartRow>,
        external_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;

    fn write<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: &'a LifecycleScope,
        write: SessionStartWrite<'a>,
        transcript: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;

    fn read<'a>(&'a self, id: Uuid) -> BoxFut<'a, Result<Option<LifecycleRow>, HandlerError>>;

    fn bind_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        retry: bool,
    ) -> BoxFut<'a, Result<TerminalBinding, HandlerError>>;

    fn effect<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        effect: LifecycleEffect,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub async fn materialize_session_start(
    _event: &mut HookEvent,
    _scope: &LifecycleScope,
    _start: StartDisposition,
    _ports: &impl StartLifecyclePorts,
) -> Result<MaterializedStart, HandlerError> {
    Err(HandlerError::SeamUnavailable {
        message: "native SessionStart lifecycle unavailable".into(),
    })
}

#[cfg(test)]
#[path = "materialize/terminal_contract_tests.rs"]
mod terminal_contract_tests;
#[cfg(test)]
#[path = "materialize/tests.rs"]
mod tests;
