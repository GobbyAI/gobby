//! The session-start admission lane: the hub's deferred startup (session_materialize.py), which
//! a deferred session's first activity hook runs on that delivery's own door.

use std::sync::Arc;

use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_workflows::engine::driver::RuleDriver;

use super::LaneHandles;
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::RegisteredTools;
use crate::hook_deferred_activation::{
    AgentInstructions, HubDeferredMaterialization, HubMaterializedActivation,
    HubTranscriptRederive, StartupClaimCommit,
};

pub(super) fn bind(_handles: &LaneHandles) {}

/// The hub's deferred startup for one delivery, with that delivery's help routing and the
/// configured transcript folders. The door runs it only through
/// [`HubDeferredMaterialization::for_delivery`], so `rules` never drives its startup there.
pub(super) fn deferred_startup(
    handles: &LaneHandles,
    rules: Arc<dyn RuleDriver>,
    tools: Arc<dyn RegisteredTools>,
    webhooks: Arc<dyn Webhooks>,
    help: Arc<dyn HelpRouting + Send + Sync>,
    agent_instructions: Arc<dyn AgentInstructions>,
    startup_claim: Arc<dyn StartupClaimCommit>,
) -> HubDeferredMaterialization {
    let status = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let folders = TranscriptFolders::new(&handles.user_home, Some(&handles.config.borrow()));
    HubDeferredMaterialization {
        pool: Arc::clone(&handles.pool),
        status: Arc::clone(&status),
        hub_machine: handles.hub,
        rules,
        tools,
        webhooks,
        help,
        body: Arc::new(HubMaterializedActivation::new(
            Arc::clone(&handles.pool),
            AgentWorkspaceBinding::new(handles.home.join("agents_workspaces")),
            handles.hub,
        )),
        transcript: Arc::new(HubTranscriptRederive::new(
            Arc::clone(&handles.pool),
            status,
            handles.hub,
            folders,
        )),
        agent_instructions,
        startup_claim,
    }
}
