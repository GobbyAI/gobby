//! The node-aware read seam the native observers read through. Every external fact an
//! observer consults (the stored session row, the live terminal registry, a provider
//! transcript, the handoff configuration, the stored tasks and their session links) arrives
//! here, so the observers themselves open no file, socket, subprocess or database. The one
//! locked session-variable mutation an observer makes, and the claim repair the claimed-task
//! reconcile writes, go through here as well.

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

/// A read's outcome: the value, an absent row or file, or a read that failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Read<T> {
    Available(T),
    Missing,
    Unavailable,
}

/// The outcome of an observer port call. A deadline stops the lifecycle pass.
#[derive(Debug, Clone, PartialEq)]
pub enum ObserverRead<T> {
    Available(T),
    Missing,
    Unavailable,
    /// The read reached a database deadline or was canceled by the database.
    Deadline,
}

/// The result of comparing a lineage claim with the observed owner before repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRepair {
    Applied,
    Stale,
}

pub(super) struct ReadDeadline;

impl<T> ObserverRead<T> {
    pub(super) fn check_deadline(self) -> Result<Self, ReadDeadline> {
        match self {
            Self::Deadline => Err(ReadDeadline),
            answer => Ok(answer),
        }
    }
}

/// The stored session fields the observers read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionRow {
    pub session_type: String,
    pub chat_mode: Option<String>,
    pub transcript_path: Option<String>,
    pub context_used_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub parent_session_id: Option<String>,
    /// The stored terminal context as stored: a JSON object, or its text.
    pub terminal_context: Option<Value>,
}

/// The context handoff configuration section; `None` fields take Python's defaults
/// (observer_context_usage.py:21-29).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextConfig {
    pub warn_tokens: Option<i64>,
    pub block_tokens: Option<i64>,
    pub small_window_tokens: Option<i64>,
    pub small_window_warn_ratio: Option<f64>,
    pub small_window_block_ratio: Option<f64>,
    pub extended_window_tokens: Option<i64>,
    pub extended_warn_tokens: Option<i64>,
    pub extended_block_tokens: Option<i64>,
    pub warn_every_tool_calls: Option<i64>,
}

/// The stored task fields the observers read (storage/tasks/_models.py:218-352). `labels`
/// and `additional_skills` are the decoded JSON as stored; a stored `Task` carries no
/// `state` payload, so the claim predicates read these columns alone.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskRow {
    pub id: String,
    pub seq_num: Option<i64>,
    pub claimed_by_session_id: Option<String>,
    pub closed_at: Option<OffsetDateTime>,
    pub is_escalated: bool,
    pub escalated_at: Option<OffsetDateTime>,
    pub labels: Option<Value>,
    pub additional_skills: Option<Value>,
    pub validation_criteria: Option<String>,
    pub category: Option<String>,
}

/// One session-task link (storage/session_tasks.py:193-217).
#[derive(Debug, Clone, PartialEq)]
pub struct TaskLink {
    pub action: String,
    pub link_created_at: Option<OffsetDateTime>,
}

/// The locked mutation `mutate_variables` runs over the stored keys; `true` writes them back.
pub type VariableMutator<'a> = Box<dyn FnOnce(&mut Map<String, Value>) -> bool + Send + 'a>;

/// The reads the native observers make. The seam also carries the one locked variable
/// mutation they make.
///
/// Implementation contract, carried from the Python readers so every implementation draws
/// the same lines:
///
/// - `session` and `terminal_live` take the verified driver session id (ruling S2). The
///   observers never read by `HookEvent.metadata._platform_session_id`, which is unverified
///   event input, though Python reads by it (workflows/hooks.py:302). The one other id
///   `session` and `is_ancestor` take is a claim's owner as the stored task names it, for the
///   claimed-task reconcile's lineage check (workflows/observers.py:391-493). A database
///   deadline or cancellation is not representable here; Python re-raises it out of the
///   dispatcher (observer_dispatch.py:76-77).
/// - `terminal_live` answers `resolve_live_for_session(session) is not None`
///   (observer_terminal_hosting.py:18-20): `Available(true)` for a live managed target,
///   `Available(false)` or `Missing` for none, `Unavailable` when the registry raised.
/// - `transcript` takes the verified driver session id. A path supplied by the event
///   must match that session's stored transcript before host access.
/// - `transcript(session_id, path, Some(bytes))` is the turn-interrupt tail read
///   (sessions/transcript_interrupt.py:23-40): expand `~`, read the last `bytes` bytes, and
///   when the read started past offset 0 drop everything up to and including the first
///   `\n` (no `\n` at all means an empty text). A blank path or an `OSError` is
///   `Unavailable` or `Missing`; both read as no records.
/// - `transcript(session_id, path, None)` is the whole-file read for the Codex collaboration mode
///   (observer_plan_mode.py:276-317). The path is used exactly as stored, with no `~`
///   expansion.
/// - Invalid UTF-8: Python decodes each JSONL line separately and skips a line that does
///   not decode. A reader must keep that property, for example by replacing each
///   undecodable line with an empty line, so one bad line does not hide the others.
/// - `mutate_variables` is `SessionVariableManager._mutate_variables` with
///   `apply_defaults=False` (workflows/state_manager.py:340-352), as gcore's `mutate_in` runs
///   it: under the session's variable lock, read the stored `keys`, hand them to the mutator,
///   and write them back only when it answers `true`. As in `mutate_in`, the scope also holds
///   the two task-selection keys; the mutator leaves them as found. A key the mutator leaves
///   outside that scope is refused. `Unavailable` is a store that raised.
/// - `variable_subset` is `get_variable_subset(session_id, keys)`
///   (workflows/state_manager.py:520-525): the stored values of `keys` layered over the
///   project's variable defaults (:527-534), absent keys left out. `Unavailable` is a store
///   that raised.
/// - `task(task_id)` is `LocalTaskManager.get_task(task_id)`: `Missing` for the
///   `TaskNotFoundError`, `ValueError` and `KeyError` the reconcile reads as no task
///   (workflows/observers.py:331-342), `Unavailable` for a store that raised anything else.
/// - `task_by_ref(project_id, task_ref)` is `LocalTaskManager.get_task(task_ref,
///   project_id=project_id)` (storage/tasks/_read.py:19-51): a task UUID, or a `#N` or `N`
///   sequence ref within `project_id`. `Missing` for the `TaskNotFoundError` and `ValueError`
///   it raises for a ref it cannot resolve, `Unavailable` for a store that raised. Each caller
///   maps the two as its own Python except clause does.
/// - `checkout_root(raw)` is `normalize_task_checkout_root` (workflows/task_claim_state.py:
///   148-155): `Path(raw).expanduser()`, then `resolve(strict=False)` of an absolute result.
///   `Missing` for a blank or relative value, which Python maps to None; a non-string is the
///   caller's None. `Unavailable` is a raise, such as `expanduser`'s RuntimeError for a home
///   it cannot determine (:151). It propagates out of `remove_claimed_task` and fails the
///   task-claim tracking (workflows/observers.py:167).
/// - `claimed_tasks_of(session_id)` is `list_tasks(claimed_by_session_id=session_id)` with
///   its defaults (storage/tasks/_manager.py:380-431): at most 50 tasks, in its hierarchical
///   order. `Unavailable` is a store that raised.
/// - `session_task_links(session_id)` is `SessionTaskManager.get_session_tasks(session_id)`
///   (storage/session_tasks.py:193-217): each link's action and its `created_at`, newest
///   first. `Unavailable` is a store that raised.
/// - `session` carries the row's `parent_session_id` and its `terminal_context` as stored,
///   for `sessions_have_continuous_terminal_context` (sessions/handoff_identity.py:28-41).
/// - `is_ancestor(ancestor, descendant)` is `SessionManager.is_ancestor`
///   (storage/sessions/_lineage_discovery.py:107-135): whether `ancestor` is on
///   `descendant`'s parent chain, a session not being its own ancestor. `Unavailable` is a
///   store that raised.
/// - `claim_task(task_id, session_id, expected_owner)` repairs an observed lineage claim.
///   The Tasks writer compares the owner and eligibility in the same transaction that moves
///   ownership, records the claim and updates both sessions' claim state. If the comparison
///   fails, it reports `ClaimRepair::Stale` without writing. Python's forced repair updates
///   the owner without comparing it to the observed owner (storage/tasks/_transitions.py:162-168).
/// - `link_task(session_id, task_id, action)` is `SessionTaskManager.link_task`
///   (storage/session_tasks.py:140-171): the session-task link, kept once per action.
///   `Unavailable` is a raise.
/// - `tdd_skill` is the declared name of the skill that a claimed task needing TDD adds to the
///   session's extra skills, or `None` when none is declared. Python hardcodes it
///   (workflows/claimed_task_extra_skills.py:33).
pub trait ObserverReads: Send + Sync {
    fn session<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, ObserverRead<SessionRow>>;
    fn terminal_live<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, ObserverRead<bool>>;
    fn transcript<'a>(
        &'a self,
        session_id: Uuid,
        path: &'a str,
        tail: Option<u64>,
    ) -> BoxFut<'a, ObserverRead<String>>;
    fn context_config(&self) -> Option<ContextConfig>;
    fn tdd_skill(&self) -> Option<String>;
    fn mutate_variables<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
        mutator: VariableMutator<'a>,
    ) -> BoxFut<'a, ObserverRead<()>>;
    fn variable_subset<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
    ) -> BoxFut<'a, ObserverRead<Map<String, Value>>>;
    fn task<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, ObserverRead<TaskRow>>;
    fn task_by_ref<'a>(
        &'a self,
        project_id: Option<&'a str>,
        task_ref: &'a str,
    ) -> BoxFut<'a, ObserverRead<TaskRow>>;
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, ObserverRead<String>>;
    fn claimed_tasks_of<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, ObserverRead<Vec<TaskRow>>>;
    fn session_task_links<'a>(
        &'a self,
        session_id: Uuid,
    ) -> BoxFut<'a, ObserverRead<Vec<TaskLink>>>;
    fn is_ancestor<'a>(
        &'a self,
        ancestor: Uuid,
        descendant: Uuid,
    ) -> BoxFut<'a, ObserverRead<bool>>;
    fn claim_task<'a>(
        &'a self,
        task_id: &'a str,
        session_id: Uuid,
        expected_owner: Uuid,
    ) -> BoxFut<'a, ObserverRead<ClaimRepair>>;
    fn link_task<'a>(
        &'a self,
        session_id: Uuid,
        task_id: &'a str,
        action: &'a str,
    ) -> BoxFut<'a, ObserverRead<()>>;
}
