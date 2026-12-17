//! Read capabilities supplied by owners outside the Sessions store.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::process_identity::terminate_matching_process;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::handoff_stage::{HandoffStageHost, HandoffTerminal, WebChatHandoff};
use crate::model::{SessionRow, TaskRefs, terminal_context};
use crate::register::recorded_process_runs;
use crate::terminal_kill::ExpiryTerminal;

type Read<'a, T> = BoxFut<'a, Result<T, DomainError>>;

/// The terminal owner verifies and binds a manually selected native pane.
pub trait NativeTerminalRepair: Send + Sync {
    fn repair(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<serde_json::Value, DomainError>>;
}

pub struct NativeTerminalRepairPort(pub std::sync::Arc<dyn NativeTerminalRepair>);

/// Verify and repair a saved native seat without a caller-selected terminal.
/// The terminal owner must recheck the stored session and prove a unique native
/// foreground before making any binding change.
pub trait AutomaticTerminalRepair: Send + Sync {
    fn repair<'a>(&'a self, session: &'a SessionRow) -> BoxFut<'a, Result<(), DomainError>>;
}

/// One summary generation request: the rendered prompt, Python's fixed system prompt, the
/// caller label and the `session_summary` feature configuration, passed through unread.
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryModelRequest {
    pub prompt: String,
    pub system_prompt: String,
    pub caller: &'static str,
    pub feature: Value,
}

/// Why a summary model produced no text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryModelFailure {
    /// No model can serve the feature; the text names the missing capability.
    Unavailable(String),
    /// The model failed; its text never leaves the process.
    Failed,
}

/// The text model summary generation calls, read through
/// `FamilyContext::extension::<SummaryModelPort>()`. The daemon inserts its adapter over
/// `gobby_ai`'s shared text-generation service.
pub trait SummaryModel: Send + Sync {
    fn generate(
        &self,
        request: SummaryModelRequest,
    ) -> BoxFut<'_, Result<String, SummaryModelFailure>>;
}

pub struct SummaryModelPort(pub std::sync::Arc<dyn SummaryModel>);

/// Observes the generate-summary single-flight. Dormant: nothing constructs one yet. When a
/// request finds a generation already running for its session and attaches to it, the route
/// calls `attached` with the session id before it awaits the shared result. The route reads it
/// through `FamilyContext::extension::<SummaryJoinPort>()` and skips the call when it is absent.
pub trait SummaryJoinObserver: Send + Sync {
    fn attached(&self, session_id: &str);
}

pub struct SummaryJoinPort(pub std::sync::Arc<dyn SummaryJoinObserver>);

pub trait DefinitionCapabilities: Send + Sync {
    /// Whether the session's enabled installed definition grants the capability.
    fn holds<'a>(&'a self, session_id: Uuid, capability: &'a str) -> Read<'a, bool>;
}

/// Binds a CLI session to the gobby terminal it runs in.
pub trait TerminalBinding: Send + Sync {
    /// A refused binding leaves the terminal as it was and is not an error.
    fn bind_session<'a>(
        &'a self,
        terminal_id: &'a str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'a, ()>;
}

/// The terminal ports until the terminal owner publishes its own.
///
/// Nothing native can stop a gobby terminal yet, so a session that owns a live one is not
/// expired here: the expiry would leave its CLI running. A session without one falls back
/// to its recorded process.
pub(crate) struct UnboundTerminals<'p> {
    pool: &'p Pool,
}

impl<'p> UnboundTerminals<'p> {
    pub(crate) fn new(pool: &'p Pool) -> Self {
        Self { pool }
    }
}

impl TerminalBinding for UnboundTerminals<'_> {
    fn bind_session<'a>(
        &'a self,
        _terminal_id: &'a str,
        _session_id: Uuid,
        _project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl ExpiryTerminal for UnboundTerminals<'_> {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async move {
            let tracked = self
                .pool
                .transaction(None, async |tx| -> Result<_, TransactionError> {
                    tx.query_opt(
                        "SELECT 1 FROM terminals
                         WHERE session_id = $1 AND state IN ('pending', 'live') LIMIT 1",
                        &[&session_id],
                    )
                    .await
                })
                .await
                .map_err(DomainError::internal)?;
            match tracked {
                None => Ok(None),
                Some(_) => Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "Terminal runtime not available",
                )),
            }
        })
    }

    fn terminate_tracked(
        &self,
        _session_id: Uuid,
        _terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async { Ok(false) })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        let killed = terminate_untracked(context);
        Box::pin(async move { killed })
    }

    /// No native activity tracker exists yet.
    fn clear_trackers(&self, _session_id: Uuid) {}
}

/// The terminal owner: it binds a session to its terminal and stops a tracked one.
pub trait SessionTerminalOwner: TerminalBinding + ExpiryTerminal {}

impl<T: TerminalBinding + ExpiryTerminal + ?Sized> SessionTerminalOwner for T {}

/// The terminal owner that registration's revival and expiry share across the Sessions
/// routes and tools. Without one they use `UnboundTerminals`.
#[derive(Clone)]
pub struct SessionTerminalsPort(pub std::sync::Arc<dyn SessionTerminalOwner>);

/// Terminate a session's recorded CLI process, only while its birth identity still
/// matches the terminal context. Returns whether the request was delivered.
pub fn terminate_untracked(context: &Map<String, Value>) -> bool {
    let pid = match context.get("parent_pid") {
        Some(Value::Number(pid)) => pid.as_u64().and_then(|pid| u32::try_from(pid).ok()),
        Some(Value::String(pid)) => pid.trim().parse().ok(),
        _ => None,
    };
    pid.is_some_and(|pid| {
        terminate_matching_process(
            pid,
            context.get("parent_create_time"),
            context.get("parent_name").and_then(Value::as_str),
        )
    })
}

/// Whether the CLI process a stored `sessions.terminal_context` records still runs, as
/// Python's `recorded_process_is_alive`. A context without a pid or start time is not.
pub fn recorded_cli_runs(stored: Option<&Value>) -> bool {
    matches!(
        terminal_context(stored),
        Some(Value::Object(context)) if recorded_process_runs(&context) == Some(true)
    )
}

/// The handoff host until the terminal and web chat owners publish theirs. It reaches no
/// live terminal and no web chat, so nothing is staged, and every later answer refuses.
pub(crate) struct UnboundHandoffHost;

const NO_HANDOFF_OWNER: &str = "no terminal owner is bound";

impl HandoffStageHost for UnboundHandoffHost {
    fn terminal_target(&self, session_id: Uuid) -> BoxFut<'_, Result<HandoffTerminal, String>> {
        Box::pin(async move { Err(format!("No live managed terminal for session {session_id}")) })
    }

    fn interrupt_observer_error(&self, _session_id: Uuid, _source: &str) -> Option<String> {
        Some(NO_HANDOFF_OWNER.to_owned())
    }

    fn revive_expired(&self, _session_id: Uuid) -> BoxFut<'_, Result<(), Value>> {
        Box::pin(async {
            Err(json!({"error_code": "terminal_unavailable", "error": NO_HANDOFF_OWNER}))
        })
    }

    fn staging_closed(&self, _machine_id: Uuid) -> bool {
        true
    }

    fn web_chat_target(&self, _session_id: Uuid) -> Option<WebChatHandoff> {
        None
    }

    fn dispatch_web_chat<'a>(
        &'a self,
        _target: Uuid,
        _session_id: Uuid,
        _attempt_id: &'a str,
        _handoff_id: Uuid,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async { Err(NO_HANDOFF_OWNER.to_owned()) })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectScope {
    Unconfined,
    Confined(Uuid),
}

#[derive(Debug)]
pub struct Worktree {
    pub id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
    pub path: PathBuf,
}

pub trait AgentsRead: Send + Sync {
    fn active_run_sessions<'a>(&'a self, session_ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>>;

    fn session_worktrees<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, Worktree>>;
}

pub trait TaskRead: Send + Sync {
    fn task_refs_by_session<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, TaskRefs>>;

    fn closed_task_count(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;
}

pub trait MemoryRead: Send + Sync {
    fn memories_created(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;
}

pub trait SkillsRead: Send + Sync {
    fn skills_used(&self, session_id: Uuid, scope: ProjectScope) -> Read<'_, i64>;
}

pub trait WorkflowAuditRead: Send + Sync {
    fn audit_events(&self, session_id: Uuid) -> Read<'_, Vec<Value>>;
}

pub trait StepInstancesRead: Send + Sync {
    fn active_step_instances(&self, session_id: Uuid) -> Read<'_, Vec<Value>>;
}

pub struct WebChatResume {
    pub active: bool,
    pub resumable: bool,
    pub acp: Option<Map<String, Value>>,
}

pub trait WebChatRead: Send + Sync {
    fn resume_candidates<'a>(
        &'a self,
        sessions: &'a [SessionRow],
    ) -> Read<'a, BTreeMap<Uuid, WebChatResume>>;
}

pub trait PipelinesRead: Send + Sync {
    fn active_execution_sessions<'a>(&'a self, session_ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>>;
}

pub trait VariableDefaultsRead: Send + Sync {
    fn defaults<'a>(&'a self, session: &'a SessionRow) -> Read<'a, Map<String, Value>>;
}

pub trait SessionVariablesRead: Send + Sync {
    fn stored_variables(&self, session_id: Uuid) -> Read<'_, Map<String, Value>>;
}
