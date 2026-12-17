use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, WaitKind};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::unavailable;

/// Values established by admission and provider translation for this delivery.
#[derive(Clone, Debug, Default)]
pub struct BeforeToolAdmission {
    pub session_id: Option<Uuid>,
    pub node_origin: bool,
    pub shell_cwd: ShellCwdProof,
    pub native_pre_tool_use: bool,
    pub grok_subagent_bound: bool,
    pub has_progress_tracker: bool,
    pub has_ownership_store: bool,
}

#[derive(Clone, Debug, Default)]
pub enum ShellCwdProof {
    #[default]
    ProvenOrNotApplicable,
    Unproven {
        read_only: bool,
        /// A value-safe diagnostic supplied by the translator.
        detail: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BeforeToolTurn {
    EnterWait(WaitKind),
    Start,
    Finish,
}

#[derive(Debug)]
pub enum BeforeToolSkillError {
    Unavailable,
    Handler(HandlerError),
}

#[derive(Debug)]
pub enum BeforeToolOwnershipError {
    /// A caller-safe refusal supplied by the ownership adapter.
    Refused(String),
    Handler(HandlerError),
}

pub trait BeforeToolPorts {
    fn admission(&self, event: &HookEvent) -> BeforeToolAdmission;

    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;

    fn bind_grok_subagent<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn transition_turn<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
        transition: BeforeToolTurn,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn resolve_skill<'a>(
        &'a self,
        tool_input: &'a Map<String, Value>,
        project: Option<&'a str>,
        session: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, BeforeToolSkillError>>;

    fn record_tool_start<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        input: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn start_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>>;

    fn reserve_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>>;

    fn begin_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
        roots: &'a [&'a str],
    ) -> BoxFut<'a, Result<bool, BeforeToolOwnershipError>>;

    fn cancel_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn release_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn complete_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn begin_shell_receipt<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub async fn before_tool(
    _event: &mut HookEvent,
    _ports: &impl BeforeToolPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::BeforeTool))
}

pub async fn after_tool(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::AfterTool))
}

#[cfg(test)]
#[path = "tool/tests.rs"]
mod tests;
