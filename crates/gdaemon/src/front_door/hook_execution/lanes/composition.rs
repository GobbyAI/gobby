//! One delivery's dispatch composition: the lanes' shared owners, joined with the owners built
//! for that delivery.

use gobby_core::mcp::ToolRegistry;
use gobby_ingress::pipeline::compaction::CompactionReader;
use gobby_ingress::pipeline::health::HealthMonitor;
use gobby_ingress::pipeline::project::ProjectReads;
use gobby_ingress::seams::HookHandlers;
use gobby_ingress::sessions::activation::DeferredMaterialization;
use gobby_ingress::sessions::lookup::TerminalChecks;
use gobby_ingress::sessions::refs::SessionRefResolver;
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::engine::driver::{PassProject, RuleDriver};

use super::Lanes;
use crate::hook_dispatch_composition::HookDispatchComposition;

mod chain;
mod checks;
mod native;
mod refusal;

pub(in crate::front_door::hook_execution) use chain::DoorPass;

/// The owners one delivery brings. Everything else comes from the lanes.
pub struct DeliveryOwners<'a> {
    pub rows: &'a HookRows<'a>,
    pub project: PassProject,
    pub terminal: &'a dyn TerminalChecks,
    /// `None` resolves session references from the hub's own rows.
    pub refs: Option<&'a dyn SessionRefResolver>,
    pub project_reads: &'a dyn ProjectReads,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    /// The delivery's [`super::DoorRuleDriver`].
    pub rules: &'a dyn RuleDriver,
    /// Lent by the delivery, which keeps the tools alive while it dispatches.
    pub mcp_registry: Option<&'a ToolRegistry>,
}

impl Lanes {
    /// The composition one delivery dispatches through.
    pub fn composition<'a>(&'a self, delivery: DeliveryOwners<'a>) -> HookDispatchComposition<'a> {
        let DeliveryOwners {
            rows,
            project,
            terminal,
            refs,
            project_reads,
            health,
            transcript,
            deferred,
            handlers,
            rules,
            mcp_registry,
        } = delivery;
        HookDispatchComposition {
            pool: &self.handles.pool,
            rows,
            coordinator: &self.handles.coordinator,
            hub_machine: self.handles.hub,
            project,
            worker: &self.handles.worker_ops,
            remaining_preparation: &*self.remaining_preparation,
            receipt_inbox: self.receipt_inbox(),
            terminal,
            refs,
            project_reads,
            health,
            transcript,
            deferred,
            handlers,
            rules,
            mcp_registry,
            observers: self.observation.observers(),
            webhooks: &*self.webhooks.webhooks,
        }
    }
}
