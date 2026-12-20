//! The agent handlers' host services on the hub: the attention self-report
//! (`_agent.py:93-108`) and the boundary summary.
//!
//! RED 5135a stub: it answers as the unbound host does. GREEN 5324 stores the self-report and
//! wires this host in place of the unbound one.

use std::sync::Arc;

use gobby_agents::attention::AttentionStore;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;
use serde_json::Value;

use super::super::SummaryScheduler;
use crate::hook_handlers::compaction::CompactionTarget;
use crate::hook_handlers::composer::agent_ports::AgentHostServices;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

#[cfg(test)]
mod tests;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until GREEN 5324 wires the agent host")
)]
pub(super) struct HubAgentHost {
    summaries: Arc<dyn SummaryScheduler>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until GREEN 5324 wires the agent host")
)]
impl HubAgentHost {
    pub(super) fn new(
        _attention: Arc<AttentionStore>,
        summaries: Arc<dyn SummaryScheduler>,
    ) -> Self {
        Self { summaries }
    }
}

impl AgentHostServices for HubAgentHost {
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
