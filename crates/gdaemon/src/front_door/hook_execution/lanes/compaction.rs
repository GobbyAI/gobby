//! The compaction lane: help routing and the compaction owners. Unbound: every prompt stays as
//! sent, as the door's help routing does today; no compaction owner is bound, and the
//! transcript reader refuses as unbound.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::pipeline::compaction::{CompactionReader, UnboundCompactionReader};
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::hook_rows::HookMutationScope;

use super::{
    CompactionDelivery, CompactionPart, HelpRoutingSource, LaneHandles, TurnComposer, WorkerHandoff,
};
use crate::hook_handlers::compaction::CompactionPorts;

/// The part records submits through `turns` and boundaries through `worker_handoff`; unbound,
/// it calls neither.
pub(super) fn part(
    _handles: &LaneHandles,
    _turns: Arc<dyn TurnComposer>,
    _worker_handoff: Arc<dyn WorkerHandoff>,
) -> Arc<dyn CompactionPart> {
    Arc::new(UnboundCompaction)
}

pub(super) fn help_routing(_handles: &LaneHandles) -> Arc<dyn HelpRoutingSource> {
    Arc::new(UnboundHelp)
}

struct UnboundCompaction;

impl CompactionPart for UnboundCompaction {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a> {
        Box::new(NoOwners {
            bound,
            scope,
            shutting_down,
            now,
        })
    }

    fn transcript(&self) -> Arc<dyn CompactionReader> {
        Arc::new(UnboundCompactionReader)
    }
}

struct NoOwners<'a> {
    bound: Option<&'a BoundSession>,
    scope: HookMutationScope,
    shutting_down: bool,
    now: DateTime<Utc>,
}

impl CompactionDelivery for NoOwners<'_> {
    fn ports(&self) -> CompactionPorts<'_> {
        CompactionPorts {
            bound: self.bound,
            scope: self.scope,
            shutting_down: self.shutting_down,
            now: self.now,
            attention: None,
            sessions: None,
            terminal: None,
            summaries: None,
        }
    }
}

struct UnboundHelp;

impl HelpRoutingSource for UnboundHelp {
    fn load(&self) -> BoxFut<'_, Arc<dyn HelpRouting + Send + Sync>> {
        Box::pin(async { Arc::new(UnboundHelp) as Arc<dyn HelpRouting + Send + Sync> })
    }
}

impl HelpRouting for UnboundHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}
