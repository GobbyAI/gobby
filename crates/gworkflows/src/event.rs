//! Shared, in-memory hook events and responses.

use gobby_sessions::approval_policy::AdmittedWrite;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::definitions::{ElicitationAction, PermissionDecision};

mod lifecycle;

pub use lifecycle::{
    HookLifecycle, LifecycleFieldError, ProtocolCursor, TurnDisposition, WaitKind, WaitResolution,
    correlate_hook_lifecycle,
};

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
    const WIRE_VALUES: [(Self, &'static str); 37] = [
        (Self::SessionStart, "session_start"),
        (Self::SessionEnd, "session_end"),
        (Self::Setup, "setup"),
        (Self::BeforeAgent, "before_agent"),
        (Self::AfterAgent, "after_agent"),
        (Self::Stop, "stop"),
        (Self::Interrupt, "interrupt"),
        (Self::UserPromptExpansion, "user_prompt_expansion"),
        (Self::BeforeTool, "before_tool"),
        (Self::AfterTool, "after_tool"),
        (Self::BeforeToolSelection, "before_tool_selection"),
        (Self::PostToolBatch, "post_tool_batch"),
        (Self::BeforeModel, "before_model"),
        (Self::AfterModel, "after_model"),
        (Self::PreModelSwitch, "pre_model_switch"),
        (Self::PostModelSwitch, "post_model_switch"),
        (Self::PreCompact, "pre_compact"),
        (Self::PostCompact, "post_compact"),
        (Self::SubagentStart, "subagent_start"),
        (Self::SubagentStop, "subagent_stop"),
        (Self::PermissionRequest, "permission_request"),
        (Self::PermissionDenied, "permission_denied"),
        (Self::Notification, "notification"),
        (Self::MessageDisplay, "message_display"),
        (Self::DirectoryAdded, "directory_added"),
        (Self::StopFailure, "stop_failure"),
        (Self::TaskCreated, "task_created"),
        (Self::TaskCompleted, "task_completed"),
        (Self::TeammateIdle, "teammate_idle"),
        (Self::InstructionsLoaded, "instructions_loaded"),
        (Self::ConfigChange, "config_change"),
        (Self::CwdChanged, "cwd_changed"),
        (Self::FileChanged, "file_changed"),
        (Self::WorktreeCreate, "worktree_create"),
        (Self::WorktreeRemove, "worktree_remove"),
        (Self::Elicitation, "elicitation"),
        (Self::ElicitationResult, "elicitation_result"),
    ];

    pub fn from_wire(value: &str) -> Option<Self> {
        Self::WIRE_VALUES
            .iter()
            .find(|(_, name)| *name == value)
            .map(|(variant, _)| *variant)
    }

    pub fn as_str(self) -> &'static str {
        Self::WIRE_VALUES
            .iter()
            .find(|(variant, _)| *variant == self)
            .map(|(_, name)| *name)
            .expect("each variant has a wire value")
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
    const WIRE_VALUES: [(Self, &'static str); 8] = [
        (Self::Agy, "agy"),
        (Self::Claude, "claude"),
        (Self::Droid, "droid"),
        (Self::Git, "git"),
        (Self::Grok, "grok"),
        (Self::Codex, "codex"),
        (Self::Pipeline, "pipeline"),
        (Self::Unknown, "unknown"),
    ];

    pub fn from_wire(value: &str) -> Option<Self> {
        Self::WIRE_VALUES
            .iter()
            .find(|(_, name)| *name == value)
            .map(|(variant, _)| *variant)
    }

    pub fn as_str(self) -> &'static str {
        Self::WIRE_VALUES
            .iter()
            .find(|(variant, _)| *variant == self)
            .map(|(_, name)| *name)
            .expect("each variant has a wire value")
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
    pub lifecycle: HookLifecycle,
}

impl HookEvent {
    /// An AGY turn-end hook that comes while the turn's work goes on: PostInvocation
    /// (AfterAgent) follows every model call, and a Stop with `fullyIdle` false comes while a
    /// command still runs, whose PostToolUse follows. Cleanup at the end of a turn skips both.
    pub fn agy_turn_continues(&self) -> bool {
        self.source == SessionSource::Agy
            && match self.event_type {
                HookEventType::AfterAgent => true,
                HookEventType::Stop => self.data.get("fully_idle") == Some(&Value::Bool(false)),
                _ => false,
            }
    }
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
    const WIRE_VALUES: [(Self, &'static str); 5] = [
        (Self::Allow, "allow"),
        (Self::Deny, "deny"),
        (Self::Ask, "ask"),
        (Self::Block, "block"),
        (Self::Modify, "modify"),
    ];

    pub fn from_wire(value: &str) -> Option<Self> {
        Self::WIRE_VALUES
            .iter()
            .find(|(_, name)| *name == value)
            .map(|(variant, _)| *variant)
    }

    pub fn as_str(self) -> &'static str {
        Self::WIRE_VALUES
            .iter()
            .find(|(variant, _)| *variant == self)
            .map(|(_, name)| *name)
            .expect("each variant has a wire value")
    }
}

pub type ContextPart = (String, String);

#[derive(Debug, Default, Clone)]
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
    /// The write of this call that a blocking rule's plan write check or workspace check let
    /// through, when no rule of the pass failed or blocked. The rule pass alone sets it. It is
    /// never read from an event, a variable or a rule, and never stored or sent out.
    pub plan_write: Option<AdmittedWrite>,
}

impl PartialEq for HookResponse {
    fn eq(&self, other: &Self) -> bool {
        self.decision == other.decision
            && self.context == other.context
            && self.system_message == other.system_message
            && self.reason == other.reason
            && self.display_content == other.display_content
            && self.modified_input == other.modified_input
            && self.auto_approve == other.auto_approve
            && self.permission_decision == other.permission_decision
            && self.updated_permissions == other.updated_permissions
            && self.retry == other.retry
            && self.watch_paths == other.watch_paths
            && self.worktree_path == other.worktree_path
            && self.elicitation_action == other.elicitation_action
            && self.elicitation_content == other.elicitation_content
            && self.elicitation_error == other.elicitation_error
            && self.modify_args == other.modify_args
            && self.trigger_action == other.trigger_action
            && self.metadata == other.metadata
            && self.plan_write == other.plan_write
    }
}

impl HookResponse {
    /// Reuse labels while they still describe the current context.
    pub fn context_contributors(&self) -> Vec<ContextPart> {
        let Some(context) = self.context.as_ref().filter(|text| !text.is_empty()) else {
            return Vec::new();
        };
        if join_context(&self.context_parts) == *context {
            return self.context_parts.clone();
        }
        vec![(String::from("response.context"), context.clone())]
    }

    /// Add nonempty contributors in order and rebuild the context string.
    pub fn add_context(&mut self, parts: impl IntoIterator<Item = ContextPart>, prepend: bool) {
        let mut added: Vec<_> = parts
            .into_iter()
            .filter(|(_, text)| !text.is_empty())
            .collect();
        if added.is_empty() {
            return;
        }
        let mut existing = self.context_contributors();
        self.context_parts = if prepend {
            added.append(&mut existing);
            added
        } else {
            existing.append(&mut added);
            existing
        };
        self.context = Some(join_context(&self.context_parts));
    }
}

fn join_context(parts: &[ContextPart]) -> String {
    parts
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
#[path = "event/tests.rs"]
mod tests;
