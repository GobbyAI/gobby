//! The agent handlers' host services on the hub: the attention self-report
//! (`_agent.py:85-108`) and the boundary summary.

use std::sync::Arc;

use gobby_agents::attention::AttentionStore;
use gobby_core::domain_error::DomainErrorClass;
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

pub(super) struct HubAgentHost {
    attention: Arc<AttentionStore>,
    summaries: Arc<dyn SummaryScheduler>,
}

impl HubAgentHost {
    pub(super) fn new(
        attention: Arc<AttentionStore>,
        summaries: Arc<dyn SummaryScheduler>,
    ) -> Self {
        Self {
            attention,
            summaries,
        }
    }
}

impl AgentHostServices for HubAgentHost {
    /// A hook that carries no report asks nothing. A report holds exactly a text and a lifetime;
    /// any other report, or one the store refuses as invalid, is dropped and the hook still
    /// answers. Only the store's own failure is an error.
    fn report_attention<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let report = match event.data.get("attention_metadata") {
                None | Some(Value::Null) => return Ok(()),
                Some(Value::Object(report))
                    if report.len() == 2
                        && report.contains_key("text")
                        && report.contains_key("ttl_ms") =>
                {
                    report
                }
                Some(_) => {
                    tracing::warn!("dropped an invalid attention self-report payload");
                    return Ok(());
                }
            };
            let entry = format!("session:{}", binding.session);
            match self
                .attention
                .set_metadata(&entry, &report["text"], &report["ttl_ms"])
                .await
            {
                Ok(_) => Ok(()),
                Err(error) if error.class() == DomainErrorClass::Validation => {
                    tracing::warn!("dropped an invalid attention self-report");
                    Ok(())
                }
                Err(_) => Err(HandlerError::Handler {
                    message: "attention_metadata_store.set: attention store unavailable".into(),
                }),
            }
        })
    }

    fn dispatch_summary<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        let target = CompactionTarget {
            id: binding.session,
            scope: binding.scope,
        };
        if crate::front_door::hook_execution::replay::detached_replay() {
            self.summaries.generate_owned(target)
        } else {
            let answer = self.summaries.schedule(target);
            Box::pin(async { answer })
        }
    }
}
