//! The reads one hook rule pass gives its condition helpers: the hub's session reads paired
//! with the caller's definition reads. The hook door and the MCP gateway build one per pass.

use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole,
};
use serde_json::{Map, Value};

use crate::hook_rule_queries::HookRuleSessionQueries;

/// Session and definition reads for one pass. Each answer is its reader's, failures included,
/// so a read neither serves stays unavailable.
pub struct HookRuleHelperQueries<'a> {
    sessions: HookRuleSessionQueries<'a>,
    definitions: Box<dyn AgentDefinitions + Send>,
}

impl<'a> HookRuleHelperQueries<'a> {
    pub fn new(
        sessions: HookRuleSessionQueries<'a>,
        definitions: Box<dyn AgentDefinitions + Send>,
    ) -> Self {
        Self {
            sessions,
            definitions,
        }
    }
}

impl SessionQueries for HookRuleHelperQueries<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        self.sessions.session(reference, project_id)
    }

    fn named_session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        self.sessions.named_session(reference, project_id)
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.sessions.has_pending_messages(session_id)
    }

    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.sessions.has_pending_stop_signal(session_id)
    }

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        self.sessions.pending_message_count(session_id)
    }

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        self.sessions.role(session_id)
    }

    fn live_terminal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<String>> {
        self.sessions.live_terminal(session_id)
    }

    fn composer<'a>(&'a mut self, terminal_id: &'a str) -> QueryFuture<'a, String> {
        self.sessions.composer(terminal_id)
    }

    fn agent_run<'a>(&'a mut self, run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        self.sessions.agent_run(run_id)
    }

    fn message<'a>(&'a mut self, message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        self.sessions.message(message_id)
    }

    fn project_context<'a>(
        &'a mut self,
        path: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        self.sessions.project_context(path)
    }

    fn assigned_run_checkout<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        self.sessions.assigned_run_checkout(session_id)
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        session_id: &'a str,
        folder: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.sessions
            .predecessor_folder_readable(session_id, folder)
    }
}

impl AgentDefinitions for HookRuleHelperQueries<'_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        self.definitions.session_definition(session_id)
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        self.definitions.named_definition(name, project_id)
    }
}
