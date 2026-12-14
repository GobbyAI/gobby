//! The reads one hook rule pass gives its condition helpers: the hub's session reads paired
//! with the caller's definition reads. It stays dormant: no pass binds it yet.

use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole,
};
use serde_json::{Map, Value};

use crate::hook_rule_queries::HookRuleSessionQueries;

/// Session and definition reads for one pass.
pub struct HookRuleHelperQueries<'a> {
    _sessions: HookRuleSessionQueries<'a>,
    _definitions: Box<dyn AgentDefinitions + Send>,
}

impl<'a> HookRuleHelperQueries<'a> {
    pub fn new(
        sessions: HookRuleSessionQueries<'a>,
        definitions: Box<dyn AgentDefinitions + Send>,
    ) -> Self {
        Self {
            _sessions: sessions,
            _definitions: definitions,
        }
    }
}

impl SessionQueries for HookRuleHelperQueries<'_> {
    fn session<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        unavailable()
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unavailable()
    }

    fn has_pending_stop_signal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unavailable()
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unavailable()
    }

    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, SessionRole> {
        unavailable()
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        unavailable()
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unavailable()
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unavailable()
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        unavailable()
    }

    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        unavailable()
    }
}

impl AgentDefinitions for HookRuleHelperQueries<'_> {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        unavailable()
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        unavailable()
    }
}

fn unavailable<'a, T>() -> QueryFuture<'a, T> {
    Box::pin(async { Err(HelperError::UnavailableReader) })
}
