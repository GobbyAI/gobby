//! One tool call as the provider asked for it: its input, its result and why it may not run.

use std::fmt;

use gobby_sessions::approval_policy::{canonicalize_shell_tool_name, is_structured_write};
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, extract_direct_exec_command,
    functions_exec_shell_input,
};
use serde_json::{Map, Value};

use crate::codex_items::{
    ToolNameMap, build_pre_tool_lifecycle_payload, extract_completed_item_payload,
};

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
    pub(super) fn usable_id(&self) -> Option<&str> {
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
    pub(super) fn value(&self) -> &Value {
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

pub(super) fn shell_command(input: &Value) -> Option<&str> {
    input.get("command")?.as_str()
}

/// A call without a name, or a shell call without a readable command, cannot be judged.
pub(super) fn check_item(name: &str, input: &Value) -> Result<(), ToolRefusal> {
    if name.trim().is_empty()
        || (canonicalize_shell_tool_name(name) == "Bash" && shell_command(input).is_none())
    {
        return Err(ToolRefusal::Item);
    }
    Ok(())
}
