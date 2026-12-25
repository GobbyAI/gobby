//! The stored state a native variable write is judged on, scripted in memory.

use std::collections::BTreeMap;
use std::future::ready;

use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole,
};
use gobby_workflows::engine::agent_tools::AuthorityQueries;
use gobby_workflows::engine::step_tools::{BoundTask, StepQueries};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The calling session of every scripted tool call.
pub const CALLER: Uuid = Uuid::from_u128(5);
/// The project of every scripted session.
pub const PROJECT: Uuid = Uuid::from_u128(77);
/// Every read [`StoredSeat`] can fail.
pub const READS: [&str; 8] = [
    "session",
    "seated",
    "role",
    "definition",
    "target",
    "registration",
    "task",
    "task_id",
];
/// The task that `#7`, `7` and `3.7` name in [`PROJECT`], which is also called `harbor`.
pub const TASK: Uuid = Uuid::from_u128(7);

/// What the hub holds about [`CALLER`].
#[derive(Clone, Debug, Default)]
pub struct StoredSeat {
    pub session: Option<SessionRecord>,
    /// The stored `_agent_type`, which may differ from the live one.
    pub role: Option<Value>,
    /// An active agent run names the session as its child, or its step instance is enabled.
    pub seated: bool,
    /// The capabilities of the session's enabled definition; `None` without one.
    pub capabilities: Option<&'static [&'static str]>,
    /// The called tool is registered as read-only.
    pub read_only: bool,
    /// The task the session's active run is bound to.
    pub task: Option<BoundTask>,
    /// The reads that fail, by name.
    pub failures: BTreeMap<&'static str, HelperError>,
}

impl StoredSeat {
    /// The operator's own terminal: no run, no depth and no role.
    pub fn operator() -> Self {
        Self {
            session: Some(record(CALLER)),
            ..Self::default()
        }
    }

    /// A spawned session running a definition that holds these capabilities.
    pub fn spawned(capabilities: &'static [&'static str]) -> Self {
        Self {
            session: Some(SessionRecord {
                agent_run_id: Some(Uuid::from_u128(6).to_string()),
                agent_depth: 1,
                ..record(CALLER)
            }),
            role: Some(Value::from("quartz")),
            seated: true,
            capabilities: Some(capabilities),
            ..Self::default()
        }
    }

    /// A seat none of whose reads answers.
    pub fn unreadable() -> Self {
        Self {
            failures: READS
                .map(|read| (read, HelperError::UnavailableReader))
                .into(),
            ..Self::default()
        }
    }

    /// The scripted answer, or the failure set for this read.
    pub fn answer<T: Send + 'static>(&self, read: &str, value: T) -> QueryFuture<'static, T> {
        let answer = match self.failures.get(read) {
            Some(error) => Err(*error),
            None => Ok(value),
        };
        Box::pin(ready(answer))
    }
}

fn record(id: Uuid) -> SessionRecord {
    SessionRecord {
        id: id.to_string(),
        project_id: Some(PROJECT.to_string()),
        ..SessionRecord::default()
    }
}

impl AuthorityQueries for StoredSeat {
    fn holds_seat<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        assert_eq!(session_id, CALLER.to_string(), "only the caller's seat");
        self.answer("seated", self.seated)
    }
}

impl StepQueries for StoredSeat {
    fn is_read_only_tool<'a>(&'a mut self, _: &'a str, _: &'a str) -> QueryFuture<'a, bool> {
        self.answer("registration", self.read_only)
    }

    fn bound_task<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<BoundTask>> {
        assert_eq!(session_id, CALLER.to_string(), "only the caller's task");
        self.answer("task", self.task.clone())
    }

    fn task_id<'a>(
        &'a mut self,
        reference: &'a str,
        project: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        let found = (project == "harbor" || project == PROJECT.to_string())
            && matches!(reference, "#7" | "7" | "3.7" | "harbor#7");
        self.answer("task_id", found.then(|| TASK.to_string()))
    }
}

impl SessionQueries for StoredSeat {
    /// Without a project, the caller by its ID. Within the caller's project, `#12` and the
    /// caller's ID name the caller, `#13` names another session and `abc` is ambiguous.
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        let caller = CALLER.to_string();
        let Some(project) = project_id else {
            let found = self.session.clone().filter(|_| reference == caller);
            return self.answer("session", found);
        };
        if project != PROJECT.to_string() {
            return self.answer("target", None);
        }
        match reference {
            "abc" => Box::pin(ready(Err(HelperError::Exception))),
            "#13" => self.answer("target", Some(record(Uuid::from_u128(13)))),
            "#12" => self.answer("target", self.session.clone()),
            id if id == caller => self.answer("target", self.session.clone()),
            _ => self.answer("target", None),
        }
    }

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        assert_eq!(session_id, CALLER.to_string(), "only the caller's role");
        self.answer("role", SessionRole::Admitted(self.role.clone()))
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unimplemented!("not an authority read")
    }

    fn has_pending_stop_signal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unimplemented!("not an authority read")
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unimplemented!("not an authority read")
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unimplemented!("not an authority read")
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        unimplemented!("not an authority read")
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unimplemented!("not an authority read")
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unimplemented!("not an authority read")
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        unimplemented!("not an authority read")
    }

    /// A workspace read: the seat has no registered task checkout.
    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        self.answer("checkout", None)
    }

    /// A workspace read: no predecessor folder is readable.
    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.answer("predecessor", false)
    }
}

impl AgentDefinitions for StoredSeat {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        assert_eq!(
            session_id,
            CALLER.to_string(),
            "only the caller's definition"
        );
        let definition = self.capabilities.map(|held| DefinitionRecord {
            name: "quartz".to_owned(),
            enabled: true,
            capabilities: held.iter().map(ToString::to_string).collect(),
            ..DefinitionRecord::default()
        });
        self.answer("definition", definition)
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        unimplemented!("not an authority read")
    }
}
