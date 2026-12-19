//! Dormant handler boundary for the admitted hook dispatcher.

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::{HandlerError, HookHandlers};
use gobby_sessions::hook_rows::HookRegistration;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::{
    after_tool::{self, AfterToolPorts},
    agent::{self, AgentPorts},
    compaction::{self, CompactionPorts},
    observation::{self, ObservationPorts},
    session_end::{self, SessionEndPorts},
    session_start::{NativeSessionStart, materialize::native::NativeStartInputs},
    stop::{self, StopPorts},
    tool::{self, BeforeToolPorts},
    worktree::{self, WorktreePorts},
};

pub mod agent_ports;
pub mod compaction_ports;
pub mod end_ports;
pub mod observation_ports;
pub mod provider_recovery;
pub mod start_authority;
pub mod stop_ports;
pub mod tool_ports;
pub mod worker_compact;
pub mod worker_handoff;
pub mod worktree_ports;

/// A single admitted delivery's native lane adapters.
pub struct DormantHookHandlers<'a, Before, After, Stop, Observe, End, Worktree> {
    pub start: NativeSessionStart<'a>,
    pub start_inputs: NativeStartInputs<'a>,
    pub before_tool: &'a Before,
    pub after_tool: &'a After,
    pub stop: &'a Stop,
    pub observe: &'a Observe,
    pub end: &'a End,
    pub worktree: &'a Worktree,
    pub agent: AgentPorts<'a>,
    pub compaction: CompactionPorts<'a>,
}

impl<Before, After, Stop, Observe, End, Worktree> HookHandlers
    for DormantHookHandlers<'_, Before, After, Stop, Observe, End, Worktree>
where
    Before: BeforeToolPorts,
    After: AfterToolPorts,
    Stop: StopPorts,
    Observe: ObservationPorts,
    End: SessionEndPorts,
    Worktree: WorktreePorts + Sync,
{
    fn has_handler(&self, _: HookEventType) -> bool {
        true
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        let inputs = NativeStartInputs {
            registration: HookRegistration {
                ..self.start_inputs.registration
            },
            ..self.start_inputs
        };
        Box::pin(self.start.handle(event, inputs))
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(session_end::session_end(event, self.end))
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            use HookEventType::*;

            match event.event_type {
                SessionStart => self.handle_session_start(event).await,
                SessionEnd => self.handle_session_end(event).await,
                BeforeTool => tool::before_tool(event, self.before_tool).await,
                AfterTool => after_tool::after_tool(event, self.after_tool).await,
                BeforeAgent => agent::before_agent(event, &self.agent).await,
                AfterAgent => agent::after_agent(event, &self.agent).await,
                SubagentStart => agent::subagent_start(event, &self.agent).await,
                SubagentStop => agent::subagent_stop(event, &self.agent).await,
                Stop => stop::stop(event, self.stop).await,
                Interrupt => stop::interrupt(event, self.stop).await,
                StopFailure => stop::stop_failure(event, self.stop).await,
                PreCompact => compaction::pre_compact(event, &self.compaction).await,
                PostCompact => compaction::post_compact(event, &self.compaction).await,
                WorktreeCreate => worktree::worktree_create(event, self.worktree).await,
                WorktreeRemove => worktree::worktree_remove(event, self.worktree).await,
                Setup => observation::setup(event, self.observe).await,
                UserPromptExpansion => {
                    observation::user_prompt_expansion(event, self.observe).await
                }
                BeforeToolSelection => {
                    observation::before_tool_selection(event, self.observe).await
                }
                PostToolBatch => observation::post_tool_batch(event, self.observe).await,
                BeforeModel => observation::before_model(event, self.observe).await,
                AfterModel => observation::after_model(event, self.observe).await,
                PreModelSwitch => observation::pre_model_switch(event, self.observe).await,
                PostModelSwitch => observation::post_model_switch(event, self.observe).await,
                PermissionRequest => observation::permission_request(event, self.observe).await,
                PermissionDenied => observation::permission_denied(event, self.observe).await,
                Notification => observation::notification(event, self.observe).await,
                MessageDisplay => observation::message_display(event, self.observe).await,
                DirectoryAdded => observation::directory_added(event, self.observe).await,
                TaskCreated => observation::task_created(event, self.observe).await,
                TaskCompleted => observation::task_completed(event, self.observe).await,
                TeammateIdle => observation::teammate_idle(event, self.observe).await,
                InstructionsLoaded => observation::instructions_loaded(event, self.observe).await,
                ConfigChange => observation::config_change(event, self.observe).await,
                CwdChanged => observation::cwd_changed(event, self.observe).await,
                FileChanged => observation::file_changed(event, self.observe).await,
                Elicitation => observation::elicitation(event, self.observe).await,
                ElicitationResult => observation::elicitation_result(event, self.observe).await,
            }
        })
    }
}

#[cfg(test)]
#[path = "composer/tests.rs"]
mod tests;
