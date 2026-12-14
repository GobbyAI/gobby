//! Read contracts the condition helpers consume. Each owner binds them with identity taken from the
//! trusted delivery, never from helper arguments. A failed or unavailable read reaches the
//! evaluator as its [`HelperError`] and never as a default answer.

use std::future::Future;
use std::pin::Pin;

use serde_json::{Map, Value as Json};

use super::HelperError;

/// A pending read: the owner's answer or its typed failure.
pub type QueryFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, HelperError>> + Send + 'a>>;

/// The session fields the helpers read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub project_id: Option<String>,
    pub parent_id: Option<String>,
    pub source: Option<String>,
    pub agent_run_id: Option<String>,
    pub agent_depth: i64,
}

/// The answer to [`SessionQueries::role`]. The host reads scope membership and role in one
/// statement.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionRole {
    /// The reader's scope holds no such session.
    Unavailable,
    /// The session is in scope; `None` when it stores no role.
    Admitted(Option<Json>),
}

/// An installed agent definition row and its validated body (`agent_models.py`), with the
/// body's defaults applied: `send_message_targets` defaults to `["parent"]`, every other list
/// to empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinitionRecord {
    /// The row's name.
    pub name: String,
    pub enabled: bool,
    /// Whether the stored body names a `terminal_backend` (`agents.py:111-114`), which no
    /// body validation rejects.
    pub terminal_backend: bool,
    pub capabilities: Vec<String>,
    pub direct_integration_commit_paths: Vec<String>,
    pub spawnable_agents: Vec<String>,
    pub spawner_capabilities: Vec<String>,
    pub fallback_agent: Option<String>,
    pub send_message_targets: Vec<String>,
    pub rule_selection: RuleSelection,
}

/// The body's rule selection with defaults applied. The reader supplies `["*"]` when
/// `include` is absent and empty lists when `rules` or `exclude` is absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleSelection {
    /// The body's name, falling back to the row's name. Agent scopes match this name.
    pub name: String,
    pub rules: Vec<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

/// A stored definition row whose body fails `AgentDefinitionBody` validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDefinition {
    /// Whether the stored body also names a `terminal_backend`.
    pub terminal_backend: bool,
}

/// The agent run that started a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentRunRecord {
    pub agent_name: Option<String>,
    pub child_session_id: Option<String>,
}

/// A stored inter-session message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageRecord {
    pub from_session: String,
    pub to_session: String,
    pub content: String,
}

/// Session reads scoped to the delivering event's project and machine.
pub trait SessionQueries {
    /// The session a reference names, resolved within `project_id` when given; `None` when it
    /// names no session.
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>>;

    /// Whether an undelivered message waits for the session.
    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool>;

    /// Whether the session has a stop signal that is not yet acknowledged.
    /// The production host uses `gobby_sessions::stop::get_signal` for an unconfined
    /// scope and `gobby_sessions::stop::get_signal_scoped` for a confined scope. It
    /// checks for a row with `acknowledged_at` unset. This read never acknowledges
    /// the signal.
    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool>;

    /// How many undelivered messages wait for the session.
    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64>;

    /// The session's stored `_agent_type` variable.
    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole>;

    /// The id of the session's live terminal, `None` when it has none
    /// (`TerminalManager.resolve_live_for_session_id`).
    fn live_terminal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<String>>;

    /// The keystroke ledger's composer state for a terminal (`read_composer(id).state`).
    fn composer<'a>(&'a mut self, terminal_id: &'a str) -> QueryFuture<'a, String>;

    /// The agent run record, `None` when there is none.
    fn agent_run<'a>(&'a mut self, run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>>;

    /// The stored message, `None` when there is none.
    fn message<'a>(&'a mut self, message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>>;

    /// `get_project_context(Path(path).expanduser())`: the project context found from `path`,
    /// `None` when there is none.
    fn project_context<'a>(
        &'a mut self,
        path: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Json>>>;

    /// `assigned_run_checkout(db, session_id)`: the run's registered worktree when the hub's
    /// Git reports that canonical spelling as its own toplevel; `None` otherwise.
    fn assigned_run_checkout<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<String>>;

    /// `predecessor_folder_readable(sessions, session_id, folder)`: whether the persistent
    /// caller may read an earlier session folder of its own definition that no live session
    /// of the project holds (`agent_workspaces.py:103-122`).
    fn predecessor_folder_readable<'a>(
        &'a mut self,
        session_id: &'a str,
        folder: &'a str,
    ) -> QueryFuture<'a, bool>;
}

/// The fields of a task row read by rule conditions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    pub has_linked_commits: bool,
    pub projected_state: String,
    pub task_type: Option<String>,
    pub labels: Vec<String>,
}

/// Read tasks and task-label authority within the caller's admitted project scope.
pub trait TaskQueries {
    /// The binding resolves sequence numbers through the global `seq_num` lookup.
    /// Apply the admitted project scope to that result and to direct references.
    /// A missing, ambiguous, or out-of-scope reference is `Ok(None)`. A failed
    /// read is `Err`.
    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>>;

    /// Resolve an ID in the binding's admitted project. An unknown reference is
    /// `Ok(None)`; a failed read stays an error.
    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>>;

    /// Return whether `session_id` belongs to the admitted scope and is the caller
    /// holding the grant for this task. Check the scope and grant with the task
    /// read in one operation, without a check-to-read gap. Return false on refusal.
    /// The condition converts failed reads to false and propagates deadline and
    /// cancellation errors.
    fn label_update_allowed<'a>(
        &'a mut self,
        session_id: &'a str,
        reference: &'a str,
    ) -> QueryFuture<'a, bool>;
}

/// Agent definition reads scoped like [`SessionQueries`].
pub trait AgentDefinitions {
    /// The enabled definition the session runs (`session_agent_definition`): `None` when the
    /// session, its role, its project or its definition is unknown, or the body is invalid.
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>>;

    /// The row `name` resolves to in `project_id`, a project row shadowing the global one
    /// (`AgentDefinitionManager.get_by_name`). Disabled rows are returned with `enabled` false;
    /// `None` when no row exists.
    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>>;
}
