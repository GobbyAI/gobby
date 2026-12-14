//! The stored agent definition rows behind the native rule driver's definition port
//! (`session_agent_definition` in `src/gobby/workflows/agent_resolver.py`, and
//! `AgentDefinitionManager.get_by_name`).

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture,
};
use gobby_workflows::engine::native_driver::DefinitionReads;

#[cfg(test)]
#[path = "hook_definition_reads_tests.rs"]
mod tests;

/// Opens a reader of the stored definition rows for each pass.
pub fn hook_definition_reads(_pool: Arc<Pool>) -> DefinitionReads {
    Arc::new(|| Box::new(HookDefinitionReads))
}

struct HookDefinitionReads;

impl AgentDefinitions for HookDefinitionReads {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async { Err(HelperError::Exception) })
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async { Err(HelperError::Exception) })
    }
}
