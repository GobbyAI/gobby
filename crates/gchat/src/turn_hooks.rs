//! The hook handle a turn's provider host holds: the tool gate, tool context, permission events
//! and the prompt-delivered report.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Instant;

use gobby_core::project_metadata::MetadataRefusal;
use gobby_sessions::approval_policy::{
    canonicalize_shell_tool_name, find_out_of_repo_write_path, has_readable_write_targets,
    is_gcode_shell_command, is_structured_write, is_write_mcp_call, load_project_approval_rules,
    matches_bash_write_pattern, resolved_write_targets,
};
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, extract_direct_exec_command,
    functions_exec_shell_input,
};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;

use crate::codex_items::{
    ToolNameMap, build_pre_tool_lifecycle_payload, extract_completed_item_payload,
};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecyclePass, LifecyclePort, PromptDelivery,
};
use crate::tool_approval::{
    ApprovalTool, ProviderPermission, needs_tool_approval, provider_permission,
};
use crate::turn_output::TurnNotifications;
use crate::ws_config::ChatMode;
use crate::ws_heartbeat::ChatState;
use crate::ws_lifecycle::{LIFECYCLE_DEADLINE, LifecycleCall};
use crate::ws_turn::{TurnHost, TurnIdentity};

/// The refusal reason when a hook gives none (Python codex_turns.py:373).
const BLOCKED_TOOL: &str = "Tool blocked by workflow";

/// What the host knows about a target's tool policy. The default means "unknown": no rule
/// matches, and no repository root admits a structured write.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TurnPolicy {
    pub project_root: Option<PathBuf>,
    pub approved_tools: Vec<String>,
    pub global_rules: Vec<String>,
}

/// One tool call, as the provider asked for it. The input may be a value that is not an object.
#[derive(Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub input: Value,
    pub tool_use_id: Option<String>,
}

impl ToolCall {
    /// The call a started Codex item describes. An item that cannot be judged is refused, never
    /// skipped.
    pub fn from_codex_item<E>(
        params: &Map<String, Value>,
        tool_name_map: ToolNameMap<'_>,
        normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
        tool_input_error: impl FnOnce(&Map<String, Value>) -> Option<String>,
        tool_use_id: Option<String>,
    ) -> Result<Self, ToolRefusal> {
        let (mut name, mut input) = build_pre_tool_lifecycle_payload(
            params,
            tool_name_map,
            normalize_display,
            tool_input_error,
        )
        .ok()
        .flatten()
        .ok_or(ToolRefusal::Item)?;
        let item = extract_completed_item_payload(params);
        let kind = ["type", "itemType"]
            .iter()
            .filter_map(|key| item.get(*key)?.as_str())
            .find(|kind| !kind.is_empty())
            .unwrap_or_default();
        let nested = item.get(kind).and_then(Value::as_object);
        let field = |key: &str| item.get(key).or_else(|| nested?.get(key));
        match kind {
            // The item's kind says what runs, whatever its tool name says.
            "commandExecution" => name = "Bash".into(),
            "fileChange" => {
                if !is_structured_write(&name) {
                    name = "Write".into();
                }
                if let (Some(changes), Some(input)) = (field("changes"), input.as_object_mut()) {
                    input.insert("changes".into(), changes.clone());
                }
            }
            "mcpToolCall" => {
                if !input.is_object() {
                    return Err(ToolRefusal::Item);
                }
            }
            _ => {
                let tool = ["tool", "name", "toolName"]
                    .iter()
                    .filter_map(|key| field(key)?.as_str())
                    .find(|tool| !tool.is_empty())
                    .unwrap_or_default();
                let tool = match field("namespace").and_then(Value::as_str) {
                    Some(namespace) if !namespace.is_empty() && !tool.contains('.') => {
                        format!("{namespace}.{tool}")
                    }
                    _ => tool.to_owned(),
                };
                let arguments = field("arguments").unwrap_or(&Value::Null);
                if DIRECT_EXEC_NAMES.contains(&tool.as_str()) {
                    let command = extract_direct_exec_command(arguments);
                    if command.is_none() || shell_command(&input) != command.as_deref() {
                        return Err(ToolRefusal::Item);
                    }
                    name = "Bash".into();
                } else if FUNCTIONS_EXEC_NAMES.contains(&tool.as_str()) {
                    let shell = functions_exec_shell_input(arguments).ok_or(ToolRefusal::Item)?;
                    name = "Bash".into();
                    input = Value::Object(shell);
                }
            }
        }
        check_item(&name, &input)?;
        Ok(Self {
            name,
            input,
            tool_use_id,
        })
    }

    /// The id that names this call. A placeholder names none.
    fn usable_id(&self) -> Option<&str> {
        self.tool_use_id
            .as_deref()
            .filter(|id| !matches!(*id, "" | "unknown"))
    }
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCall").finish_non_exhaustive()
    }
}

/// One finished tool call.
#[derive(Clone, PartialEq)]
pub struct ToolResult {
    pub name: String,
    pub input: Value,
    pub response: Value,
    pub is_error: Option<bool>,
    pub tool_use_id: Option<String>,
    pub pending: bool,
    pub mcp_server: Option<String>,
    pub mcp_tool: Option<String>,
}

impl fmt::Debug for ToolResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolResult").finish_non_exhaustive()
    }
}

/// The input an allowed call runs with. A host that cannot replace its input must refuse
/// `Replaced`.
#[derive(Clone, PartialEq)]
pub enum ToolInput {
    Unchanged(Value),
    Replaced(Value),
}

impl ToolInput {
    fn value(&self) -> &Value {
        match self {
            Self::Unchanged(input) | Self::Replaced(input) => input,
        }
    }
}

impl fmt::Debug for ToolInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unchanged(_) => "Unchanged",
            Self::Replaced(_) => "Replaced",
        })
    }
}

/// Why a tool call may not run.
#[derive(Clone, PartialEq, Eq)]
pub enum ToolRefusal {
    /// The call has no usable name, or its command or input cannot be judged.
    Item,
    /// A hook refused, with its reason.
    Hook(String),
    /// The hook failed, was late, or gave an answer that cannot be used.
    HookFailed,
    /// The hook pipeline cannot name the session.
    HookSession,
    OutsideProject,
    PlanMode,
    /// The project's approval rules cannot be read.
    Metadata,
    /// The provider must refuse this use because persistence could not be confirmed.
    ApprovalUnconfirmed,
    /// The turn is over.
    Stopped,
}

impl fmt::Debug for ToolRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Item => "Item",
            Self::Hook(_) => "Hook",
            Self::HookFailed => "HookFailed",
            Self::HookSession => "HookSession",
            Self::OutsideProject => "OutsideProject",
            Self::PlanMode => "PlanMode",
            Self::Metadata => "Metadata",
            Self::ApprovalUnconfirmed => "ApprovalUnconfirmed",
            Self::Stopped => "Stopped",
        })
    }
}

impl fmt::Display for ToolRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApprovalUnconfirmed => {
                f.write_str("Always-approve choice could not be confirmed")
            }
            other => fmt::Debug::fmt(other, f),
        }
    }
}

/// The context a conversation owes its next prompt. A turn removes exactly the entries it
/// carried, so an entry is shared by identity.
pub(crate) type ContextQueue = Arc<Mutex<Vec<Arc<str>>>>;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Context a tool hook returned. The host takes it for live use, or dropping it queues it for the
/// conversation's next prompt.
#[must_use]
pub struct ToolContext {
    text: Option<String>,
    queue: ContextQueue,
}

impl ToolContext {
    pub fn take(mut self) -> Option<String> {
        self.text.take()
    }
}

impl Drop for ToolContext {
    fn drop(&mut self) {
        if let Some(text) = self.text.take() {
            locked(&self.queue).push(text.into());
        }
    }
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext").finish_non_exhaustive()
    }
}

/// A call that waits for the user.
#[must_use]
pub struct PendingAsk {
    hooks: TurnHooks,
    name: String,
    input: ToolInput,
    plan_write: PlanWrite,
}

impl PendingAsk {
    /// The input to show the user, and the one an approval runs.
    pub fn input(&self) -> &Value {
        self.input.value()
    }

    /// The user approved the call. The guards run again, because the mode or the policy may have
    /// changed while the user decided.
    pub async fn confirm(self) -> Result<ToolInput, ToolRefusal> {
        self.hooks
            .decide(&self.name, self.input.value(), &self.plan_write)
            .await?;
        self.hooks.running()?;
        Ok(self.input)
    }
}

impl fmt::Debug for PendingAsk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAsk").finish_non_exhaustive()
    }
}

#[derive(Debug)]
#[must_use]
pub enum ToolGate {
    Allow(ToolInput),
    Ask(PendingAsk),
    Refuse(ToolRefusal),
}

#[derive(Debug)]
#[must_use]
pub struct GateAnswer {
    pub gate: ToolGate,
    pub context: ToolContext,
}

/// What a BeforeTool hook answered for a call that may continue or was refused.
struct HookAnswer {
    refusal: Option<ToolRefusal>,
    asks: bool,
    auto_approve: bool,
    replaced: Option<Value>,
    /// Taken by the first call that uses the answer.
    context: Mutex<Option<String>>,
    plan_write: PlanWrite,
}

/// What the rules said about a structured write in plan mode.
#[derive(Clone, Default)]
enum PlanWrite {
    /// No answer, or one for another mode.
    #[default]
    Refused,
    /// No rule judged the write, so a person decides about this call.
    Ask,
    /// A rule let the write through to these resolved files.
    Admitted(Vec<PathBuf>),
}

/// `None` when no hook judges the call.
type HookOutcome = Result<Option<Arc<HookAnswer>>, ToolRefusal>;
type AnswerCell = Arc<OnceCell<HookOutcome>>;

/// The answer to one call. It belongs to the chat mode its event carried.
struct StoredAnswer {
    id: String,
    name: String,
    input: Value,
    mode: Option<ChatMode>,
    cell: AnswerCell,
}

/// What the turn's prompt carried and has not settled.
#[derive(Default)]
struct Owed {
    reserved: Option<PromptDelivery>,
    carried: Vec<Arc<str>>,
}

struct Turn {
    state: Weak<Mutex<ChatState>>,
    host: Arc<dyn TurnHost>,
    port: Option<Arc<dyn LifecyclePort>>,
    target: TurnIdentity,
    provider: String,
    stopped: AtomicBool,
    queue: ContextQueue,
    owed: tokio::sync::Mutex<Owed>,
    answers: Mutex<Vec<StoredAnswer>>,
    notifications: Mutex<TurnNotifications>,
}

/// How the approval decision treats a call that no guard refused.
struct Approval {
    asks: bool,
    /// Only a person answers, for this call alone.
    needs_person: bool,
    rules_readable: bool,
}

/// One turn's hooks. Clones share the turn; every clone stops with it.
#[derive(Clone)]
pub struct TurnHooks {
    turn: Arc<Turn>,
}

/// Stops the turn's hooks when the turn ends, is aborted or is dropped.
pub(crate) struct StopOnDrop(TurnHooks);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl TurnHooks {
    pub(crate) fn new(
        state: Arc<Mutex<ChatState>>,
        host: Arc<dyn TurnHost>,
        port: Option<Arc<dyn LifecyclePort>>,
        target: TurnIdentity,
        provider: String,
        queue: ContextQueue,
        notifications: TurnNotifications,
    ) -> Self {
        Self {
            turn: Arc::new(Turn {
                state: Arc::downgrade(&state),
                host,
                port,
                target,
                provider,
                stopped: AtomicBool::new(false),
                queue,
                owed: tokio::sync::Mutex::default(),
                answers: Mutex::default(),
                notifications: Mutex::new(notifications),
            }),
        }
    }

    pub(crate) fn provider_mode(&self, mode: ChatMode, provider_mode_id: &str) -> bool {
        let target = &self.turn.target;
        let Some(state) = self.turn.state.upgrade() else {
            return false;
        };
        let mut state = locked(&state);
        let Some((live, config)) = state.conversations.get(&target.conversation_id) else {
            return false;
        };
        if self.running().is_err()
            || live.project_id != target.project_id
            || live.session_id != target.session_id
            || state.unsettled_modes.contains(&target.conversation_id)
            || mode.level() > config.mode.level()
        {
            return false;
        }
        if mode == config.mode {
            state.provider_modes.remove(&target.conversation_id);
        } else {
            state
                .provider_modes
                .insert(target.conversation_id.clone(), mode);
        }
        self.notifications()
            .mode_changed(&state, mode, provider_mode_id);
        true
    }

    pub(crate) fn plan_approved(&self) {
        let Some(state) = self.turn.state.upgrade() else {
            return;
        };
        let mut state = locked(&state);
        state
            .provider_modes
            .remove(&self.turn.target.conversation_id);
        self.notifications().split = true;
    }

    pub(crate) fn notifications(&self) -> MutexGuard<'_, TurnNotifications> {
        locked(&self.turn.notifications)
    }

    pub(crate) fn with_notifications<T>(
        &self,
        action: impl FnOnce(Option<&ChatState>, &mut TurnNotifications) -> T,
    ) -> T {
        // A delivery must enqueue before releasing either lock. When callers also
        // hold the host session, its lock precedes these two.
        let state = self.turn.state.upgrade();
        let state = state.as_deref().map(locked);
        action(state.as_deref(), &mut self.notifications())
    }

    pub(crate) fn live_model(&self) -> Option<String> {
        self.turn.host.live_model(&self.turn.target)
    }

    pub(crate) fn stop(&self) {
        self.turn.stopped.store(true, Ordering::SeqCst);
    }

    pub(crate) fn stop_on_drop(&self) -> StopOnDrop {
        StopOnDrop(self.clone())
    }

    /// The context the turn's prompt carries: the queued tool context, then the BeforeAgent
    /// context. All of it stays owed until `prompt_delivered`.
    pub(crate) async fn carry(
        &self,
        agent_context: Option<String>,
        reserved: Option<PromptDelivery>,
    ) -> Option<String> {
        let carried = locked(&self.turn.queue).clone();
        let parts: Vec<&str> = carried
            .iter()
            .map(|text| &**text)
            .chain(agent_context.as_deref())
            .collect();
        let injected = (!parts.is_empty()).then(|| parts.join("\n\n"));
        *self.turn.owed.lock().await = Owed { reserved, carried };
        injected
    }

    /// Judges a call before it runs: the item, the hook, the write and plan guards, then the
    /// approval rules.
    pub async fn before_tool(&self, call: ToolCall) -> GateAnswer {
        let mut context = self.context(None);
        let gate = self
            .judge(call, &mut context)
            .await
            .unwrap_or_else(ToolGate::Refuse);
        GateAnswer { gate, context }
    }

    pub async fn after_tool(&self, result: ToolResult) -> ToolContext {
        let mut data = Map::from_iter([
            ("tool_name".into(), result.name.into()),
            ("tool_input".into(), result.input),
            ("tool_response".into(), result.response),
        ]);
        let id = result.tool_use_id;
        for (key, value) in [
            ("is_error", result.is_error.map(Value::from)),
            ("tool_use_id", id.clone().map(Value::from)),
            ("verification_execution_id", id.map(Value::from)),
            ("_verification_pending", result.pending.then(|| true.into())),
            ("mcp_server", result.mcp_server.map(Value::from)),
            ("mcp_tool", result.mcp_tool.map(Value::from)),
        ] {
            if let Some(value) = value {
                data.insert(key.into(), value);
            }
        }
        self.observe(LifecycleEvent::AfterTool, Value::Object(data))
            .await
    }

    pub async fn pre_compact(&self, trigger: &str) -> ToolContext {
        self.observe(LifecycleEvent::PreCompact, json!({"trigger": trigger}))
            .await
    }

    /// Reports that a plan waits for approval. Only a refusal has an effect.
    pub async fn plan_permission(&self, interaction_id: &str) -> Result<(), ToolRefusal> {
        let data = json!({
            "interaction_id": interaction_id,
            "permission_type": "plan",
            "_gobby_wait_kind": "approval",
        });
        self.permission(LifecycleEvent::PlanPermissionRequest, data)
            .await
    }

    /// Reports that a tool waits for approval. Only a refusal has an effect.
    pub async fn tool_permission(
        &self,
        tool_use_id: &str,
        tool_name: &str,
    ) -> Result<(), ToolRefusal> {
        let data = json!({
            "tool_use_id": tool_use_id,
            "permission_type": "tool",
            "tool_name": tool_name,
            "_gobby_wait_kind": "approval",
        });
        self.permission(LifecycleEvent::ToolPermissionRequest, data)
            .await
    }

    /// Reports that the provider has the prompt, which settles what the prompt carried. A failed
    /// report leaves all of it owed. The lock is held over the acknowledgement, so concurrent
    /// reports settle once.
    pub async fn prompt_delivered(&self) -> Result<(), LifecycleError> {
        let mut owed = self.turn.owed.lock().await;
        if self.running().is_err() {
            return Err(LifecycleError::Unavailable);
        }
        if let (Some(port), Some(delivery)) = (&self.turn.port, owed.reserved.as_mut()) {
            port.acknowledge_prompt(delivery, Instant::now() + LIFECYCLE_DEADLINE)
                .await?;
        }
        owed.reserved = None;
        let carried = std::mem::take(&mut owed.carried);
        locked(&self.turn.queue).retain(|text| !carried.iter().any(|old| Arc::ptr_eq(old, text)));
        Ok(())
    }

    fn running(&self) -> Result<(), ToolRefusal> {
        if self.turn.stopped.load(Ordering::SeqCst) {
            Err(ToolRefusal::Stopped)
        } else {
            Ok(())
        }
    }

    fn context(&self, text: Option<String>) -> ToolContext {
        ToolContext {
            text,
            queue: Arc::clone(&self.turn.queue),
        }
    }

    /// Read the effective mode for a running turn with a settled mode.
    pub(crate) fn settled_mode(&self) -> Result<ChatMode, ToolRefusal> {
        let Some((mode, false)) = self.mode() else {
            return Err(ToolRefusal::Stopped);
        };
        self.running()?;
        Ok(mode)
    }

    /// The conversation's mode, and whether a change of it is unsettled. `None` when the live
    /// conversation is gone or belongs to another identity.
    pub(crate) fn mode(&self) -> Option<(ChatMode, bool)> {
        let target = &self.turn.target;
        let state = self.turn.state.upgrade()?;
        let state = locked(&state);
        let (live, config) = state.conversations.get(&target.conversation_id)?;
        (live.project_id == target.project_id && live.session_id == target.session_id).then(|| {
            (
                state.effective_mode(&target.conversation_id, config.mode),
                state.unsettled_modes.contains(&target.conversation_id),
            )
        })
    }

    pub(crate) fn event_mode(&self) -> Option<ChatMode> {
        self.mode().map(|(mode, _)| mode)
    }

    /// The mode the rules judge in. A change that is unsettled counts as plan mode.
    fn rule_mode(&self) -> Option<ChatMode> {
        self.mode()
            .map(|(mode, unsettled)| if unsettled { ChatMode::Plan } else { mode })
    }

    /// The resolved files a rule let the write `id` through to in plan mode.
    pub(crate) fn admitted_write(&self, id: &str) -> Option<Vec<PathBuf>> {
        let answers = locked(&self.turn.answers);
        answers
            .iter()
            .rev()
            .filter(|stored| stored.id == id)
            .find_map(|stored| match stored.cell.get() {
                Some(Ok(Some(answer))) => match &answer.plan_write {
                    PlanWrite::Admitted(targets) => Some(targets.clone()),
                    _ => None,
                },
                _ => None,
            })
    }

    /// One hook evaluation. `None` without a port or when web chat does not own the event.
    async fn evaluate(
        &self,
        event: LifecycleEvent,
        data: Value,
        mode: Option<ChatMode>,
    ) -> Result<Option<LifecyclePass>, ToolRefusal> {
        let Some(port) = &self.turn.port else {
            return Ok(None);
        };
        let call = LifecycleCall::for_mode(port, &self.turn.target, &self.turn.provider, mode)
            .ok_or(ToolRefusal::HookSession)?;
        Ok(call.evaluate(event, data).await)
    }

    /// An event whose decision has no effect. The tool has run, so its context is kept even when
    /// the turn stops meanwhile.
    async fn observe(&self, event: LifecycleEvent, data: Value) -> ToolContext {
        if self.running().is_err() {
            return self.context(None);
        }
        match self.evaluate(event, data, self.rule_mode()).await {
            Ok(Some(LifecyclePass {
                decision: LifecycleDecision::Response(response),
                ..
            })) => self.context(response_context(&response)),
            _ => self.context(None),
        }
    }

    async fn permission(&self, event: LifecycleEvent, data: Value) -> Result<(), ToolRefusal> {
        self.running()?;
        let pass = self.evaluate(event, data, self.rule_mode()).await;
        self.running()?;
        match pass {
            Ok(Some(LifecyclePass {
                decision: LifecycleDecision::Response(response),
                ..
            })) => {
                refusal_reason(&response).map_or(Ok(()), |reason| Err(ToolRefusal::Hook(reason)))
            }
            _ => Ok(()),
        }
    }

    async fn judge(
        &self,
        call: ToolCall,
        context: &mut ToolContext,
    ) -> Result<ToolGate, ToolRefusal> {
        self.running()?;
        check_item(&call.name, &call.input)?;
        let answer = self.hook(&call).await?;
        let (mut hook_asks, mut auto_approve, mut replaced) = (false, false, None);
        let mut plan_write = PlanWrite::Refused;
        if let Some(answer) = answer {
            context.text = locked(&answer.context).take();
            self.running()?;
            if let Some(refusal) = &answer.refusal {
                return Err(refusal.clone());
            }
            hook_asks = answer.asks;
            auto_approve = answer.auto_approve;
            replaced = answer.replaced.clone();
            plan_write = answer.plan_write.clone();
        }
        let input = replaced.map_or(ToolInput::Unchanged(call.input), ToolInput::Replaced);
        let approval = self.decide(&call.name, input.value(), &plan_write).await?;
        // The hook's approval answers the question and nothing else.
        let approved = auto_approve
            && !hook_asks
            && !approval.needs_person
            && approval.rules_readable
            && matches!(input, ToolInput::Replaced(_));
        self.running()?;
        if hook_asks || (approval.asks && !approved) {
            return Ok(ToolGate::Ask(PendingAsk {
                hooks: self.clone(),
                name: call.name,
                input,
                plan_write,
            }));
        }
        Ok(ToolGate::Allow(input))
    }

    /// The BeforeTool answer. Equal calls with one usable id share an evaluation, as long as the
    /// chat mode stays the same.
    async fn hook(&self, call: &ToolCall) -> HookOutcome {
        let Some(id) = call.usable_id() else {
            let outcome = self.evaluate_tool(call, self.rule_mode()).await;
            return outcome;
        };
        loop {
            self.running()?;
            let mode = self.rule_mode();
            let cell = self.answer_cell(id, call, mode);
            // A call that waited evaluates again when the running one was dropped.
            let outcome = cell
                .get_or_try_init(async || {
                    if self.running().is_ok() && self.rule_mode() != mode {
                        return Err(());
                    }
                    Ok(match self.running() {
                        Ok(()) => self.evaluate_tool(call, mode).await,
                        Err(stopped) => Err(stopped),
                    })
                })
                .await
                .cloned();
            let failed = match &outcome {
                Ok(Ok(Some(answer))) => answer.refusal == Some(ToolRefusal::HookFailed),
                Ok(Ok(None)) => false,
                Ok(Err(_)) | Err(()) => true,
            };
            if failed {
                locked(&self.turn.answers).retain(|stored| !Arc::ptr_eq(&stored.cell, &cell));
            }
            if let Ok(outcome) = outcome {
                return outcome;
            }
        }
    }

    fn answer_cell(&self, id: &str, call: &ToolCall, mode: Option<ChatMode>) -> AnswerCell {
        let mut answers = locked(&self.turn.answers);
        if let Some(stored) = answers.iter().find(|stored| {
            stored.id == id
                && stored.mode == mode
                && stored.name == call.name
                && stored.input == call.input
        }) {
            return Arc::clone(&stored.cell);
        }
        let cell = AnswerCell::default();
        answers.push(StoredAnswer {
            id: id.to_owned(),
            name: call.name.clone(),
            input: call.input.clone(),
            mode,
            cell: Arc::clone(&cell),
        });
        cell
    }

    async fn evaluate_tool(&self, call: &ToolCall, mode: Option<ChatMode>) -> HookOutcome {
        let mut data = json!({"tool_name": call.name, "tool_input": call.input});
        if let Some(id) = call.usable_id() {
            data["tool_use_id"] = id.into();
        }
        let pass = self
            .evaluate(LifecycleEvent::BeforeTool, data, mode)
            .await?;
        Ok(pass.map(|pass| {
            let answered = matches!(pass.decision, LifecycleDecision::Response(_));
            let mut answer = HookAnswer::new(pass.decision);
            if answered && mode == Some(ChatMode::Plan) {
                answer.plan_write = pass.plan_write.map_or(PlanWrite::Ask, PlanWrite::Admitted);
            }
            Arc::new(answer)
        }))
    }

    /// The guards and the approval rules for the input that will run, under the policy, rules and
    /// mode of this moment. `plan_write` is what the rules said about the call in plan mode.
    async fn decide(
        &self,
        name: &str,
        input: &Value,
        plan_write: &PlanWrite,
    ) -> Result<Approval, ToolRefusal> {
        self.running()?;
        let policy = self.turn.host.tool_policy(&self.turn.target);
        let rules = project_rules(policy.project_root.clone()).await;
        self.running()?;
        let mode = self.mode();
        check_item(name, input)?;
        let empty = Map::new();
        let fields = input.as_object().unwrap_or(&empty);
        let writes = is_structured_write(name);
        let proxies = name == "mcp__gobby__call_tool";
        if (writes && !has_readable_write_targets(fields)) || (proxies && !input.is_object()) {
            return Err(ToolRefusal::Item);
        }

        let is_claude = self.turn.provider == "claude";
        // An unsettled or unknown mode gets the plan guards and the normal question.
        let settled = mode.and_then(|(mode, unsettled)| (!unsettled).then_some(mode));
        let planning = matches!(settled, None | Some(ChatMode::Plan));
        let root = policy.project_root.as_deref();
        // The rules may have seen another input, so the one that runs is compared.
        let admitted = match (plan_write, root) {
            (PlanWrite::Admitted(targets), Some(root)) if planning => {
                resolved_write_targets(name, fields, root)
                    .is_some_and(|own| own.iter().all(|target| targets.contains(target)))
            }
            _ => false,
        };
        match root {
            None if writes => return Err(ToolRefusal::OutsideProject),
            Some(root)
                if !(admitted && settled == Some(ChatMode::Plan))
                    && find_out_of_repo_write_path(name, fields, root).is_some() =>
            {
                return Err(ToolRefusal::OutsideProject);
            }
            _ => {}
        }
        let needs_person = planning && writes && matches!(plan_write, PlanWrite::Ask);
        if planning {
            let refused = if writes {
                !admitted && !needs_person
            } else if canonicalize_shell_tool_name(name) == "Bash" {
                !is_gcode_shell_command(fields)
                    && (is_claude || shell_command(input).is_none_or(matches_bash_write_pattern))
            } else {
                is_claude && proxies && is_write_mcp_call(fields)
            };
            if refused {
                return Err(ToolRefusal::PlanMode);
            }
        }

        let rules_readable = rules.is_ok();
        let tool = ApprovalTool {
            name,
            input: fields,
        };
        let asks = match settled {
            Some(ChatMode::Bypass) => false,
            Some(ChatMode::Plan) if writes => false,
            _ if is_claude => needs_tool_approval(
                settled.unwrap_or(ChatMode::Normal),
                tool,
                &policy.approved_tools,
                &policy.global_rules,
                || rules,
            ),
            _ => match provider_permission(
                &[tool],
                &policy.approved_tools,
                &policy.global_rules,
                rules,
            ) {
                ProviderPermission::Allow => false,
                ProviderPermission::Ask => true,
                ProviderPermission::Refuse => return Err(ToolRefusal::Metadata),
            },
        };
        Ok(Approval {
            asks: asks || needs_person,
            needs_person,
            rules_readable,
        })
    }
}

impl fmt::Debug for TurnHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnHooks").finish_non_exhaustive()
    }
}

impl HookAnswer {
    fn new(decision: LifecycleDecision) -> Self {
        let mut answer = Self {
            refusal: None,
            asks: false,
            auto_approve: false,
            replaced: None,
            context: Mutex::default(),
            plan_write: PlanWrite::Refused,
        };
        let mut response = match decision {
            LifecycleDecision::NoDecision => return answer,
            LifecycleDecision::Blocked { .. } => {
                answer.refusal = Some(ToolRefusal::HookFailed);
                return answer;
            }
            LifecycleDecision::Response(response) => response,
        };
        answer.context = Mutex::new(response_context(&response));
        answer.auto_approve = response.get("auto_approve") == Some(&Value::Bool(true));
        answer.replaced = response
            .remove("modified_input")
            .filter(|input| !input.is_null());
        let decision = response.get("decision").and_then(Value::as_str);
        answer.asks = decision == Some("ask");
        answer.refusal = match decision {
            Some("block" | "deny") => refusal_reason(&response).map(ToolRefusal::Hook),
            Some("allow" | "ask") if answer.replaced.as_ref().is_none_or(Value::is_object) => None,
            Some("modify") if answer.replaced.as_ref().is_some_and(Value::is_object) => None,
            _ => Some(ToolRefusal::HookFailed),
        };
        answer
    }
}

/// The context a response carries, trimmed; `None` when blank.
pub(crate) fn response_context(response: &Map<String, Value>) -> Option<String> {
    let text = response.get("context")?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The reason of a response that blocks or denies.
fn refusal_reason(response: &Map<String, Value>) -> Option<String> {
    matches!(
        response.get("decision").and_then(Value::as_str),
        Some("block" | "deny")
    )
    .then(|| {
        response
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .unwrap_or(BLOCKED_TOOL)
            .to_owned()
    })
}

fn shell_command(input: &Value) -> Option<&str> {
    input.get("command")?.as_str()
}

/// A call without a name, or a shell call without a readable command, cannot be judged.
fn check_item(name: &str, input: &Value) -> Result<(), ToolRefusal> {
    if name.trim().is_empty()
        || (canonicalize_shell_tool_name(name) == "Bash" && shell_command(input).is_none())
    {
        return Err(ToolRefusal::Item);
    }
    Ok(())
}

/// The project's approval rules, read off the runtime's threads. No root holds no rules.
async fn project_rules(root: Option<PathBuf>) -> Result<Vec<String>, MetadataRefusal> {
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    tokio::task::spawn_blocking(move || load_project_approval_rules(&root, LIFECYCLE_DEADLINE))
        .await
        .unwrap_or(Err(MetadataRefusal::Unreadable(std::io::ErrorKind::Other)))
}
