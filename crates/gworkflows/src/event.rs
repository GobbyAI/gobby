//! Shared, in-memory hook events and responses.

use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::definitions::{ElicitationAction, PermissionDecision};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEventType {
    SessionStart,
    SessionEnd,
    Setup,
    BeforeAgent,
    AfterAgent,
    Stop,
    Interrupt,
    UserPromptExpansion,
    BeforeTool,
    AfterTool,
    BeforeToolSelection,
    PostToolBatch,
    BeforeModel,
    AfterModel,
    PreModelSwitch,
    PostModelSwitch,
    PreCompact,
    PostCompact,
    SubagentStart,
    SubagentStop,
    PermissionRequest,
    PermissionDenied,
    Notification,
    MessageDisplay,
    DirectoryAdded,
    StopFailure,
    TaskCreated,
    TaskCompleted,
    TeammateIdle,
    InstructionsLoaded,
    ConfigChange,
    CwdChanged,
    FileChanged,
    WorktreeCreate,
    WorktreeRemove,
    Elicitation,
    ElicitationResult,
}

impl HookEventType {
    pub fn from_wire(_value: &str) -> Option<Self> {
        None
    }

    pub fn as_str(self) -> &'static str {
        ""
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionSource {
    Agy,
    Claude,
    Droid,
    Git,
    Grok,
    Codex,
    Pipeline,
    Unknown,
}

impl SessionSource {
    pub fn from_wire(_value: &str) -> Option<Self> {
        None
    }

    pub fn as_str(self) -> &'static str {
        ""
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HookEvent {
    pub event_type: HookEventType,
    pub session_id: String,
    pub source: SessionSource,
    pub timestamp: OffsetDateTime,
    pub data: Map<String, Value>,
    pub machine_id: Option<String>,
    pub cwd: Option<String>,
    pub user_id: Option<String>,
    pub project_id: Option<String>,
    pub task_id: Option<String>,
    pub workflow_id: Option<String>,
    pub metadata: Map<String, Value>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HookDecision {
    #[default]
    Allow,
    Deny,
    Ask,
    Block,
    Modify,
}

impl HookDecision {
    pub fn from_wire(_value: &str) -> Option<Self> {
        None
    }

    pub fn as_str(self) -> &'static str {
        ""
    }
}

pub type ContextPart = (String, String);

#[derive(Debug, Default, Clone, PartialEq)]
pub struct HookResponse {
    pub decision: HookDecision,
    pub context: Option<String>,
    pub system_message: Option<String>,
    pub reason: Option<String>,
    pub display_content: Option<String>,
    pub modified_input: Option<Map<String, Value>>,
    pub auto_approve: bool,
    pub permission_decision: Option<PermissionDecision>,
    pub updated_permissions: Option<Vec<Map<String, Value>>>,
    pub retry: bool,
    pub watch_paths: Option<Vec<String>>,
    pub worktree_path: Option<String>,
    pub elicitation_action: Option<ElicitationAction>,
    pub elicitation_content: Option<Map<String, Value>>,
    pub elicitation_error: Option<String>,
    pub modify_args: Option<Map<String, Value>>,
    pub trigger_action: Option<String>,
    pub metadata: Map<String, Value>,
    pub context_parts: Vec<ContextPart>,
}

impl HookResponse {
    pub fn context_contributors(&self) -> Vec<ContextPart> {
        Vec::new()
    }

    pub fn add_context(&mut self, _parts: impl IntoIterator<Item = ContextPart>, _prepend: bool) {}
}

#[cfg(test)]
#[path = "event/tests.rs"]
mod tests;
