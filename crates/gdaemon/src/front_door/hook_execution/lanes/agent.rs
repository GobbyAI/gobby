//! The agent and subagent lane: background wait clearing, and the agent host services. Unbound:
//! each host service refuses as unbound when the hook asks something of it.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;
use serde_json::Value;

use super::{BackgroundWaits, LaneHandles, SummaryScheduler};
use crate::hook_handlers::compaction::CompactionTarget;
use crate::hook_handlers::composer::agent_ports::AgentHostServices;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

mod background_waits;
mod host;
#[cfg(test)]
mod tests;

pub(super) fn background_waits(handles: &LaneHandles) -> Arc<dyn BackgroundWaits> {
    Arc::new(background_waits::PoolBackgroundWaits::new(Arc::clone(
        &handles.pool,
    )))
}

/// The host services send every summary request to `summaries`.
pub(super) fn agent_host(
    _handles: &LaneHandles,
    summaries: Arc<dyn SummaryScheduler>,
) -> Arc<dyn AgentHostServices> {
    Arc::new(UnboundAgentHost { summaries })
}

struct UnboundAgentHost {
    summaries: Arc<dyn SummaryScheduler>,
}

impl AgentHostServices for UnboundAgentHost {
    /// A hook that carries no report asks nothing (_agent.py:98-100), so only a dropped report
    /// is an error.
    fn report_attention<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        let answer = match event.data.get("attention_metadata") {
            None | Some(Value::Null) => Ok(()),
            Some(_) => Err(HandlerError::SeamUnavailable {
                message: "the agent lane's attention report is unbound".to_owned(),
            }),
        };
        Box::pin(async { answer })
    }

    fn dispatch_summary<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        let answer = self.summaries.schedule(CompactionTarget {
            id: binding.session,
            scope: binding.scope,
        });
        Box::pin(async { answer })
    }
}
