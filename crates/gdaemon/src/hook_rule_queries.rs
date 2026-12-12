//! Owner reads for the dormant native hook rule pass.

use gobby_core::postgres_pool::Pool;
use gobby_sessions::ports::ProjectScope;
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentRunRecord, MessageRecord, QueryFuture, SessionQueries, SessionRecord,
};
use serde_json::{Map, Value};

/// Session helper host for one pass, limited to the admitted caller's scope.
pub struct HookRuleSessionQueries<'a> {
    _pool: &'a Pool,
    _scope: ProjectScope,
}

impl<'a> HookRuleSessionQueries<'a> {
    pub fn new(pool: &'a Pool, scope: ProjectScope) -> Self {
        Self {
            _pool: pool,
            _scope: scope,
        }
    }
}

impl SessionQueries for HookRuleSessionQueries<'_> {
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

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unavailable()
    }

    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<Value>> {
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

fn unavailable<'a, T>() -> QueryFuture<'a, T> {
    Box::pin(async { Err(HelperError::UnavailableReader) })
}
