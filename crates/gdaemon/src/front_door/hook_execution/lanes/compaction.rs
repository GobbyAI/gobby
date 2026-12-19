//! The compaction lane: help routing. Unbound: every prompt stays as sent, as the door's help
//! routing does today.

use std::sync::Arc;

use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};

use super::LaneHandles;

pub(super) fn help_routing(_handles: &LaneHandles) -> Arc<dyn HelpRouting + Send + Sync> {
    Arc::new(UnboundHelp)
}

struct UnboundHelp;

impl HelpRouting for UnboundHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}
