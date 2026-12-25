//! The hook handle a turn's provider host holds: the tool gate, tool context, permission events
//! and the prompt-delivered report. Inert until the GREEN change of #27265.

use std::fmt;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::codex_items::ToolNameMap;
use crate::lifecycle::LifecycleError;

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
        _params: &Map<String, Value>,
        _tool_name_map: ToolNameMap<'_>,
        _normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
        _tool_input_error: impl FnOnce(&Map<String, Value>) -> Option<String>,
        _tool_use_id: Option<String>,
    ) -> Result<Self, ToolRefusal> {
        Err(ToolRefusal::Metadata)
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
            Self::Stopped => "Stopped",
        })
    }
}

/// Context a tool hook returned. The host takes it for live use, or dropping it queues it for the
/// conversation's next prompt.
#[derive(Default)]
#[must_use]
pub struct ToolContext {
    _text: Option<String>,
}

impl ToolContext {
    pub fn take(self) -> Option<String> {
        None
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
    input: ToolInput,
}

impl PendingAsk {
    /// The input to show the user, and the one an approval runs.
    pub fn input(&self) -> &Value {
        match &self.input {
            ToolInput::Unchanged(input) | ToolInput::Replaced(input) => input,
        }
    }

    /// The user approved the call.
    pub async fn confirm(self) -> Result<ToolInput, ToolRefusal> {
        Err(ToolRefusal::Metadata)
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

/// One turn's hooks. Clones share the turn; every clone stops with it.
#[derive(Clone, Default)]
pub struct TurnHooks {
    _turn: (),
}

impl TurnHooks {
    pub async fn before_tool(&self, _call: ToolCall) -> GateAnswer {
        GateAnswer {
            gate: ToolGate::Refuse(ToolRefusal::Metadata),
            context: ToolContext::default(),
        }
    }

    pub async fn after_tool(&self, _result: ToolResult) -> ToolContext {
        ToolContext::default()
    }

    pub async fn pre_compact(&self, _trigger: &str) -> ToolContext {
        ToolContext::default()
    }

    /// Reports that a plan waits for approval. Only a refusal has an effect.
    pub async fn plan_permission(&self, _interaction_id: &str) -> Result<(), ToolRefusal> {
        Ok(())
    }

    /// Reports that a tool waits for approval. Only a refusal has an effect.
    pub async fn tool_permission(
        &self,
        _tool_use_id: &str,
        _tool_name: &str,
    ) -> Result<(), ToolRefusal> {
        Ok(())
    }

    /// Reports that the provider has the prompt, which settles what the prompt carried.
    pub async fn prompt_delivered(&self) -> Result<(), LifecycleError> {
        Ok(())
    }
}

impl fmt::Debug for TurnHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnHooks").finish_non_exhaustive()
    }
}
