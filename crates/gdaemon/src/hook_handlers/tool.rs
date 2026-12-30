use std::fmt;

use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::execution_chain::{FUNCTIONS_EXEC_NAMES, validate_functions_exec_wrapper};
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse, SessionSource, WaitKind};
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

/// Facts supplied by the composer from admission and trusted normalization of this delivery.
/// A provider payload cannot supply these facts directly.
#[derive(Clone, Debug, Default)]
pub struct BeforeToolAdmission {
    pub session_id: Option<Uuid>,
    /// The admitted session or caller's verified project scope.
    pub project_id: Option<String>,
    pub node_origin: bool,
    pub shell_cwd: ShellCwdProof,
    pub native_pre_tool_use: bool,
    pub grok_subagent_bound: bool,
    pub has_progress_tracker: bool,
    pub has_ownership_store: bool,
    pub canonical_read_only: bool,
    /// Presence requests Git ownership even when no roots survive normalization.
    pub git_operation_roots: Option<Vec<String>>,
    /// The correlated wrapper execution, or the provider's verified request ID.
    pub execution_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub enum ShellCwdProof {
    #[default]
    ProvenOrNotApplicable,
    Unproven {
        read_only: bool,
        /// A value-safe diagnostic supplied by the translator.
        detail: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BeforeToolTurn {
    EnterWait(WaitKind),
    Start,
    Finish,
}

#[derive(Debug)]
pub enum BeforeToolSkillError {
    /// No usable router catalog is installed: the call goes through as a native one.
    Unavailable,
    /// The installed skills or the session's exclusions could not be read: the call is refused.
    Unreadable,
    Handler(HandlerError),
}

impl fmt::Display for BeforeToolSkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("skill resolution unavailable"),
            Self::Unreadable => f.write_str("installed skills unreadable"),
            Self::Handler(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for BeforeToolSkillError {}

#[derive(Debug)]
pub enum BeforeToolOwnershipError {
    /// A caller-safe refusal supplied by the ownership adapter.
    Refused(String),
    Handler(HandlerError),
}

impl fmt::Display for BeforeToolOwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::Handler(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for BeforeToolOwnershipError {}

pub trait BeforeToolPorts: Sync {
    /// Project only authenticated binding and adapter-owned facts for this event.
    fn admission(&self, event: &HookEvent) -> BeforeToolAdmission;

    /// Resolve an authorized project in this caller's scope. Cwd is only a hint.
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;

    /// Update inherited Grok binding without changing normalized tool input.
    /// The owner handles expected counter-write faults; an unexpected error aborts the handler.
    fn bind_grok_subagent<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    /// Preserve the owner's wait-token and composer guards for this transition.
    fn transition_turn<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
        transition: BeforeToolTurn,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn resolve_skill<'a>(
        &'a self,
        tool_input: &'a Map<String, Value>,
        project: Option<&'a str>,
        session: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, BeforeToolSkillError>>;

    fn record_tool_start<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        input: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn start_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>>;

    fn reserve_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>>;

    fn begin_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
        roots: &'a [&'a str],
    ) -> BoxFut<'a, Result<bool, BeforeToolOwnershipError>>;

    /// Cancel only this admitted session's matching execution, if it exists.
    fn cancel_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    /// Release only reservations made for this event's execution, if any.
    fn release_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn complete_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn begin_shell_receipt<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// Compose the BeforeTool body in Python's effect order (_tool.py:54–219).
/// The dispatcher's rule pass and outer response observers remain separate.
pub async fn before_tool(
    event: &mut HookEvent,
    ports: &impl BeforeToolPorts,
) -> Result<HookResponse, HandlerError> {
    let admission = ports.admission(event);
    if let ShellCwdProof::Unproven {
        read_only: false,
        detail,
    } = &admission.shell_cwd
    {
        return Ok(shell_cwd_refusal(admission.node_origin, detail.as_deref()));
    }

    let session = admission.session_id;
    let fallback_project;
    let project = match admission.project_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Some(id),
        None => {
            fallback_project =
                required(session, ports.resolve_project(event.cwd.as_deref())).await?;
            fallback_project.as_deref()
        }
    };
    if let Some(session) = session {
        if event.source == SessionSource::Grok && admission.grok_subagent_bound {
            required(Some(session), ports.bind_grok_subagent(event, session)).await?;
        }
        let transition = event
            .lifecycle
            .wait_kind
            .map_or(BeforeToolTurn::Start, BeforeToolTurn::EnterWait);
        best_effort(
            "transition turn",
            ports.transition_turn(event, session, transition),
        )
        .await;
    }

    let tool = event
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let input = event.data.get("tool_input");
    if event.source == SessionSource::Codex
        && FUNCTIONS_EXEC_NAMES.contains(&tool)
        && !admission.native_pre_tool_use
        && let Some(reason) = event
            .data
            .get("arguments")
            .or(input)
            .and_then(validate_functions_exec_wrapper)
    {
        finish_tool(event, ports, session).await;
        return Ok(block(reason));
    }

    if tool == "Skill" {
        let empty = Map::new();
        let input = match input {
            None => &empty,
            Some(value) => value.as_object().ok_or_else(|| {
                warn_failure(session, "skill input not an object");
                HandlerError::Handler {
                    message: "Skill tool input must be an object".into(),
                }
            })?,
        };
        let resolved = FenceCapture::cut(ports.resolve_skill(input, project, session));
        let (resolved, unreadable) = match resolved.await {
            Ok(resolved) => (resolved, "installed skills unreadable"),
            Err(_) => (Err(BeforeToolSkillError::Unreadable), "cutoff passed"),
        };
        match resolved {
            Ok(Some(response)) => {
                if response.decision == HookDecision::Block {
                    finish_tool(event, ports, session).await;
                }
                return Ok(response);
            }
            Ok(None) => {}
            Err(BeforeToolSkillError::Unavailable) => {
                tracing::warn!(target: "gobby.hooks", "Skill resolution unavailable");
                return Ok(HookResponse::default());
            }
            Err(error @ BeforeToolSkillError::Unreadable) => {
                warn_failure(session, unreadable);
                finish_tool(event, ports, session).await;
                return Err(HandlerError::SeamUnavailable {
                    message: error.to_string(),
                });
            }
            Err(BeforeToolSkillError::Handler(error)) => return Err(unanswered(error)),
        }
    }

    let Some(session) = session else {
        return Ok(HookResponse::default());
    };
    if admission.has_progress_tracker {
        let empty = Value::Object(Map::new());
        best_effort(
            "record tool start",
            ports.record_tool_start(session, tool, input.unwrap_or(&empty)),
        )
        .await;
    }
    if admission.has_ownership_store {
        if let Some(refusal) = prepare_tool_ownership(event, ports, session, &admission).await? {
            return Ok(refusal);
        }
        if tool == "Bash"
            && matches!(admission.shell_cwd, ShellCwdProof::ProvenOrNotApplicable)
            && !admission.canonical_read_only
        {
            best_effort(
                "begin shell receipt",
                ports.begin_shell_receipt(event, session),
            )
            .await;
        }
    }
    Ok(HookResponse::default())
}

async fn prepare_tool_ownership(
    event: &HookEvent,
    ports: &impl BeforeToolPorts,
    session: Uuid,
    admission: &BeforeToolAdmission,
) -> Result<Option<HookResponse>, HandlerError> {
    use BeforeToolOwnershipError::{Handler, Refused};

    let roots = admission.git_operation_roots.as_deref();
    let execution = admission
        .execution_id
        .as_deref()
        .filter(|id| !id.is_empty());
    let mut binding_started = false;
    let started = Instant::now();
    let result = FenceCapture::cut(async {
        if roots.is_some() && execution.is_none() {
            return Err(Refused("Git operation blocked: a durable tool execution ID is required. Retry through a tool call that provides its execution ID.".into()));
        }
        ports.start_task_binding(event, session).await?;
        binding_started = true;
        ports.reserve_edit_path(event, session).await?;
        if let (Some(roots), Some(execution)) = (roots, execution) {
            let roots: Vec<_> = roots.iter().map(String::as_str).collect();
            if !ports.begin_git_operation(session, execution, &roots).await? {
                return Err(Refused("Git operation blocked: Gobby could not establish operation ownership. Retry after the repository and daemon are available.".into()));
            }
        }
        Ok(())
    })
    .await;
    let error = match result {
        Ok(Ok(())) => return Ok(None),
        Ok(Err(error)) => error,
        Err(passed) => {
            tracing::warn!(
                target: "gobby.hooks",
                session_id = %session,
                reason = %"ownership preparation cutoff passed",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "BeforeTool handler failed"
            );
            Handler(HandlerError::SeamUnavailable {
                message: passed.to_string(),
            })
        }
    };

    let refusal = match (roots.is_some(), error) {
        (true, Refused(reason)) => Ok(format!("Git operation ownership preflight failed: {reason}")),
        (true, Handler(_)) => Ok("Git operation blocked: operation ownership preflight failed. Retry after the repository and daemon are available.".into()),
        (false, Refused(reason)) => Ok(reason),
        (false, Handler(error)) => Err(unanswered(error)),
    };
    // Whatever the cleanup leaves behind, the refusal stays.
    if roots.is_some() {
        tracing::warn!(target: "gobby.hooks", "Git operation ownership preflight failed");
        if let Some(execution) = execution {
            best_effort(
                "cancel Git operation",
                ports.cancel_git_operation(session, execution),
            )
            .await;
        }
    }
    best_effort("release edit path", ports.release_edit_path(event, session)).await;
    if binding_started {
        let mut failed = event.clone();
        failed
            .metadata
            .insert("is_failure".into(), Value::Bool(true));
        best_effort(
            "complete failed task binding",
            ports.complete_task_binding(&failed, session),
        )
        .await;
    }
    finish_tool(event, ports, Some(session)).await;
    refusal.map(|reason| Some(block(reason)))
}

async fn finish_tool(event: &HookEvent, ports: &impl BeforeToolPorts, session: Option<Uuid>) {
    if let Some(session) = session {
        best_effort(
            "finish refused tool",
            ports.transition_turn(event, session, BeforeToolTurn::Finish),
        )
        .await;
    }
}

/// An effect the decision does not depend on. It ends at the hook's cutoff, so the answer still
/// reaches the client.
async fn best_effort(step: &'static str, effect: BoxFut<'_, Result<(), HandlerError>>) {
    if !matches!(FenceCapture::cut(effect).await, Ok(Ok(()))) {
        tracing::warn!(target: "gobby.hooks", step, "BeforeTool effect failed");
    }
}

/// A step the decision depends on, ended at the hook's cutoff.
async fn required<T>(
    session: Option<Uuid>,
    step: BoxFut<'_, Result<T, HandlerError>>,
) -> Result<T, HandlerError> {
    match FenceCapture::cut(step).await {
        Ok(done) => done.map_err(unanswered),
        Err(passed) => {
            warn_failure(session, "cutoff passed");
            Err(HandlerError::SeamUnavailable {
                message: passed.to_string(),
            })
        }
    }
}

/// Logs the fixed reason of a failure that no port logs; never the tool's input.
fn warn_failure(session: Option<Uuid>, reason: &'static str) {
    tracing::warn!(
        target: "gobby.hooks",
        session_id = session.map(tracing::field::display),
        %reason,
        "BeforeTool handler failed"
    );
}

/// `error` as the hook answers it: a step that failed at the cutoff refuses the tool, where
/// [`HandlerError::Handler`] would let it run.
fn unanswered(error: HandlerError) -> HandlerError {
    match error {
        HandlerError::Handler { message }
            if FenceCapture::cutoff().is_some_and(|cutoff| Instant::now() >= cutoff) =>
        {
            HandlerError::SeamUnavailable { message }
        }
        error => error,
    }
}

pub(crate) fn shell_cwd_refusal(node_origin: bool, detail: Option<&str>) -> HookResponse {
    let retry = if node_origin {
        "On this node, retry with a command beginning cd '/absolute/task/worktree' && followed by one command, with no additional directory changes or subshells."
    } else {
        "Retry with one exec_command per functions.exec cell: a single call whose cmd and absolute workdir are literal strings in that cell's source; do not use load() or a variable for workdir."
    };
    let detail = detail
        .filter(|detail| !detail.is_empty())
        .map_or_else(String::new, |detail| format!("{detail}. "));
    block(format!(
        "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. {detail}{retry}"
    ))
}

fn block(reason: String) -> HookResponse {
    HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason),
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "tool/tests.rs"]
mod tests;
