//! Stored session fields and transport projections.

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::json::{CANONICAL, Json, dumps};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

/// The persisted `sessions` row. Nullable columns retain their storage values;
/// transport adapters apply endpoint defaults and enrichment.
#[derive(Clone, Debug)]
pub struct SessionRow {
    pub id: Uuid,
    pub external_id: String,
    pub machine_id: Uuid,
    pub source: String,
    pub project_id: Uuid,
    pub status: Option<String>,
    pub transcript_path: Option<String>,
    pub summary_path: Option<String>,
    pub summary_markdown: Option<String>,
    pub handoff_markdown: Option<String>,
    pub summary_source_context_hash: Option<String>,
    pub summary_generation_mode: Option<String>,
    pub summary_generated_at: Option<DateTime<Utc>>,
    pub git_branch: Option<String>,
    pub parent_session_id: Option<Uuid>,
    pub transcript_processed: Option<bool>,
    pub transcript_processing_failure_count: i32,
    pub transcript_processing_last_error_code: Option<String>,
    pub transcript_processing_last_error: Option<String>,
    pub transcript_processing_last_failed_at: Option<DateTime<Utc>>,
    pub reasoning_effort: Option<String>,
    pub agent_depth: Option<i32>,
    pub spawned_by_agent_id: Option<String>,
    pub workflow_name: Option<String>,
    pub agent_run_id: Option<Uuid>,
    pub context_injected: Option<bool>,
    pub original_prompt: Option<String>,
    pub usage_input_tokens: Option<i64>,
    pub usage_output_tokens: Option<i64>,
    pub usage_cache_creation_tokens: Option<i64>,
    pub usage_cache_read_tokens: Option<i64>,
    pub context_window: Option<i32>,
    pub context_used_tokens: Option<i32>,
    pub context_usage_ratio: Option<f64>,
    pub context_usage_source: Option<String>,
    pub context_usage_confidence: Option<String>,
    pub context_usage_updated_at: Option<DateTime<Utc>>,
    pub last_prompt_input_tokens: Option<i32>,
    pub last_prompt_uncached_input_tokens: Option<i32>,
    pub last_prompt_cache_read_tokens: Option<i32>,
    pub last_prompt_cache_creation_tokens: Option<i32>,
    pub last_completion_output_tokens: Option<i32>,
    pub terminal_context: Option<Value>,
    pub seq_num: Option<i32>,
    pub model: Option<String>,
    pub is_local: bool,
    pub had_edits: Option<bool>,
    pub chat_mode: Option<String>,
    pub message_count: Option<i32>,
    pub turn_count: Option<i32>,
    pub tool_call_count: Option<i32>,
    pub last_assistant_content: Option<String>,
    pub approved_tools_json: Option<Value>,
    pub session_type: String,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub workspace_path: Option<String>,
    pub workspace_generation: i32,
    pub startup_claim_generation: i32,
    pub startup_claim_owner: Option<String>,
    pub startup_claim_state: String,
    pub status_line: Option<String>,
    /// The project's name from the reads' `LEFT JOIN projects`; not a session column.
    pub project_name: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct TaskRefs {
    // Outer None omits a field. Some(None) emits null. A list can be empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_task_refs: Option<Option<Vec<i32>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_task_refs: Option<Option<Vec<i32>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_task_refs: Option<Option<Vec<i32>>>,
}

/// The brief MCP list projection.
/// Timestamp strings are rendered at the transport boundary.
#[derive(Debug, Serialize)]
pub struct McpSessionBrief {
    #[serde(rename = "ref")]
    pub session_ref: String,
    pub external_id: String,
    pub source: String,
    pub project_id: Uuid,
    pub reasoning_effort: Option<String>,
    pub status: Option<String>,
    pub git_branch: Option<String>,
    pub summary_generation_mode: Option<String>,
    pub summary_generated_at: Option<String>,
    pub model: Option<String>,
    pub is_local: bool,
    pub had_edits: bool,
    pub message_count: Option<i32>,
    pub turn_count: Option<i32>,
    pub tool_call_count: Option<i32>,
    pub session_type: String,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<String>,
    pub workspace_path: Option<String>,
    pub workspace_generation: i32,
    pub can_proxy_attach: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity: Option<String>,
    pub seq_num: Option<i32>,
    #[serde(flatten)]
    pub task_refs: TaskRefs,
    pub id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct McpSession {
    #[serde(rename = "ref")]
    pub session_ref: String,
    pub external_id: String,
    pub machine_id: Uuid,
    pub source: String,
    pub project_id: Uuid,
    pub reasoning_effort: Option<String>,
    pub status: Option<String>,
    pub transcript_path: Option<String>,
    pub summary_path: Option<String>,
    pub summary_markdown: Option<String>,
    pub handoff_markdown: Option<String>,
    pub summary_source_context_hash: Option<String>,
    pub summary_generation_mode: Option<String>,
    pub summary_generated_at: Option<String>,
    pub git_branch: Option<String>,
    pub parent_session_id: Option<Uuid>,
    pub agent_depth: i32,
    pub spawned_by_agent_id: Option<String>,
    pub workflow_name: Option<String>,
    pub agent_run_id: Option<Uuid>,
    pub context_injected: bool,
    pub original_prompt: Option<String>,
    pub usage_input_tokens: i64,
    pub usage_output_tokens: i64,
    pub usage_cache_creation_tokens: i64,
    pub usage_cache_read_tokens: i64,
    pub context_window: Option<i32>,
    pub context_used_tokens: Option<i32>,
    pub context_usage_ratio: Option<f64>,
    pub context_usage_source: Option<String>,
    pub context_usage_confidence: Option<String>,
    pub context_usage_updated_at: Option<String>,
    pub last_prompt_input_tokens: Option<i32>,
    pub last_prompt_uncached_input_tokens: Option<i32>,
    pub last_prompt_cache_read_tokens: Option<i32>,
    pub last_prompt_cache_creation_tokens: Option<i32>,
    pub last_completion_output_tokens: Option<i32>,
    pub model: Option<String>,
    pub is_local: bool,
    pub terminal_context: Option<Value>,
    pub had_edits: bool,
    pub chat_mode: Option<String>,
    pub message_count: Option<i32>,
    pub turn_count: Option<i32>,
    pub tool_call_count: Option<i32>,
    pub last_assistant_content: Option<String>,
    /// A stored object or array as Python's canonical JSON text; a scalar as stored.
    pub approved_tools_json: Option<Value>,
    pub session_type: String,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<String>,
    pub workspace_path: Option<String>,
    pub workspace_generation: i32,
    pub startup_claim_generation: i32,
    pub startup_claim_owner: Option<String>,
    pub startup_claim_state: String,
    pub can_proxy_attach: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity: Option<String>,
    pub seq_num: Option<i32>,
    #[serde(flatten)]
    pub task_refs: TaskRefs,
    pub id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct HttpSession {
    #[serde(flatten)]
    pub session: McpSession,
    /// Included on operator lists. A parentless session serializes this field as null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_parent_session_id: Option<Option<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_line: Option<Option<String>>,
    /// Joined for `ref`; Python's reply does not carry it.
    #[serde(skip)]
    pub project_name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<Option<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_resumable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_blocked_reason: Option<Option<String>>,
    #[serde(flatten)]
    pub activity: Option<SessionActivity>,
}

/// Enrichment emitted only for HTTP detail reads.
#[derive(Debug, Serialize)]
pub struct SessionActivity {
    pub tasks_closed: i64,
    pub memories_created: i64,
    pub skills_used: i64,
    pub commit_count: i64,
}

/// Python's `LIVE_SESSION_STATUS_ORDER`, used for terminal ownership and live delegation.
pub const TERMINAL_OWNER_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

impl TaskRefs {
    /// The loaded refs of a session linked to no task.
    pub(crate) fn none() -> Self {
        let empty = || Some(Some(Vec::new()));
        Self {
            claimed_task_refs: empty(),
            created_task_refs: empty(),
            closed_task_refs: empty(),
        }
    }
}

impl McpSessionBrief {
    /// Python's `Session.from_row(row).to_brief()` with `task_refs` hydrated.
    pub fn from_row(row: &SessionRow, task_refs: TaskRefs) -> Self {
        let terminal_context = terminal_context(row.terminal_context.as_ref());
        Self {
            session_ref: session_ref(row),
            external_id: row.external_id.clone(),
            source: row.source.clone(),
            project_id: row.project_id,
            reasoning_effort: row.reasoning_effort.clone(),
            status: row.status.clone(),
            git_branch: row.git_branch.clone(),
            summary_generation_mode: row.summary_generation_mode.clone(),
            summary_generated_at: row.summary_generated_at.as_ref().map(isoformat),
            model: row.model.clone(),
            is_local: row.is_local,
            had_edits: row.had_edits.unwrap_or(false),
            message_count: row.message_count,
            turn_count: row.turn_count,
            tool_call_count: row.tool_call_count,
            session_type: row.session_type.clone(),
            sandbox_enabled: row.sandbox_enabled,
            sandbox_policy_hash: row.sandbox_policy_hash.clone(),
            workspace_path: row.workspace_path.clone(),
            workspace_generation: row.workspace_generation,
            can_proxy_attach: can_proxy_attach(row, terminal_context.as_ref()),
            created_at: isoformat(&row.created_at),
            updated_at: isoformat(&row.updated_at),
            last_activity: Some(isoformat(&row.last_activity)),
            seq_num: row.seq_num,
            task_refs,
            id: row.id,
        }
    }
}

impl McpSession {
    /// Python's `Session.from_row(row).to_dict()` with `task_refs` hydrated.
    pub fn from_row(row: &SessionRow, task_refs: TaskRefs) -> Self {
        let terminal_context = terminal_context(row.terminal_context.as_ref());
        Self {
            session_ref: session_ref(row),
            external_id: row.external_id.clone(),
            machine_id: row.machine_id,
            source: row.source.clone(),
            project_id: row.project_id,
            reasoning_effort: row.reasoning_effort.clone(),
            status: row.status.clone(),
            transcript_path: row.transcript_path.clone(),
            summary_path: row.summary_path.clone(),
            summary_markdown: row.summary_markdown.clone(),
            handoff_markdown: row.handoff_markdown.clone(),
            summary_source_context_hash: row.summary_source_context_hash.clone(),
            summary_generation_mode: row.summary_generation_mode.clone(),
            summary_generated_at: row.summary_generated_at.as_ref().map(isoformat),
            git_branch: row.git_branch.clone(),
            parent_session_id: row.parent_session_id,
            agent_depth: row.agent_depth.unwrap_or(0),
            spawned_by_agent_id: row.spawned_by_agent_id.clone(),
            workflow_name: row.workflow_name.clone(),
            agent_run_id: row.agent_run_id,
            context_injected: row.context_injected.unwrap_or(false),
            original_prompt: row.original_prompt.clone(),
            usage_input_tokens: row.usage_input_tokens.unwrap_or(0),
            usage_output_tokens: row.usage_output_tokens.unwrap_or(0),
            usage_cache_creation_tokens: row.usage_cache_creation_tokens.unwrap_or(0),
            usage_cache_read_tokens: row.usage_cache_read_tokens.unwrap_or(0),
            context_window: row.context_window,
            context_used_tokens: row.context_used_tokens,
            context_usage_ratio: row.context_usage_ratio,
            context_usage_source: row.context_usage_source.clone(),
            context_usage_confidence: row.context_usage_confidence.clone(),
            context_usage_updated_at: row.context_usage_updated_at.as_ref().map(isoformat),
            last_prompt_input_tokens: row.last_prompt_input_tokens,
            last_prompt_uncached_input_tokens: row.last_prompt_uncached_input_tokens,
            last_prompt_cache_read_tokens: row.last_prompt_cache_read_tokens,
            last_prompt_cache_creation_tokens: row.last_prompt_cache_creation_tokens,
            last_completion_output_tokens: row.last_completion_output_tokens,
            model: row.model.clone(),
            is_local: row.is_local,
            can_proxy_attach: can_proxy_attach(row, terminal_context.as_ref()),
            terminal_context,
            had_edits: row.had_edits.unwrap_or(false),
            chat_mode: row.chat_mode.clone(),
            message_count: row.message_count,
            turn_count: row.turn_count,
            tool_call_count: row.tool_call_count,
            last_assistant_content: row.last_assistant_content.as_deref().map(text_tail),
            approved_tools_json: approved_tools(row.approved_tools_json.as_ref()),
            session_type: row.session_type.clone(),
            sandbox_enabled: row.sandbox_enabled,
            sandbox_policy_hash: row.sandbox_policy_hash.clone(),
            workspace_path: row.workspace_path.clone(),
            workspace_generation: row.workspace_generation,
            startup_claim_generation: row.startup_claim_generation,
            startup_claim_owner: row.startup_claim_owner.clone(),
            startup_claim_state: row.startup_claim_state.clone(),
            created_at: isoformat(&row.created_at),
            updated_at: isoformat(&row.updated_at),
            last_activity: Some(isoformat(&row.last_activity)),
            seq_num: row.seq_num,
            task_refs,
            id: row.id,
        }
    }
}

/// Python's `Session.ref`: `<project name or ID>#<seq>`, or the ID without a sequence.
pub(crate) fn session_ref(row: &SessionRow) -> String {
    session_ref_text(
        row.id,
        row.project_id,
        row.project_name.as_deref(),
        row.seq_num,
    )
}

pub(crate) fn session_ref_text(
    id: Uuid,
    project_id: Uuid,
    project_name: Option<&str>,
    seq_num: Option<i32>,
) -> String {
    let Some(seq) = seq_num else {
        return id.to_string();
    };
    match project_name.map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name}#{seq}"),
        _ => format!("{project_id}#{seq}"),
    }
}

/// Python's `can_proxy_attach`: a terminal session in a live status whose
/// context names a Gobby terminal.
fn can_proxy_attach(row: &SessionRow, context: Option<&Value>) -> bool {
    row.session_type == "terminal"
        && row
            .status
            .as_deref()
            .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
        && context
            .and_then(Value::as_object)
            .and_then(|context| context.get("gobby_terminal_id"))
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
}

/// The terminal context Python's `Session.from_row` holds. The row loader hands an
/// object or array on as sorted canonical text and `parse_terminal_context` reads
/// it back, so keys come out sorted at every depth. A stored string is parsed as
/// JSON text; any other scalar reads as no context.
pub(crate) fn terminal_context(stored: Option<&Value>) -> Option<Value> {
    match stored? {
        value @ (Value::Object(_) | Value::Array(_)) => Some(sorted(value)),
        Value::String(text) if !text.is_empty() => serde_json::from_str(text).ok(),
        _ => None,
    }
}

/// The row loader's `approved_tools_json`: an object or array as Python's
/// canonical JSON text, any other value as stored.
fn approved_tools(stored: Option<&Value>) -> Option<Value> {
    match stored? {
        Value::Null => None,
        value @ (Value::Object(_) | Value::Array(_)) => {
            dumps(&Json::from(value), CANONICAL).ok().map(Value::String)
        }
        value => Some(value.clone()),
    }
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|&(key, _)| key);
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Python's `assistant_text_tail`: the last 500 characters.
pub(crate) fn text_tail(text: &str) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(500)).collect()
}

/// Python's `datetime.isoformat()` of a UTC value: `+00:00`, with microseconds
/// only when they are nonzero.
pub fn isoformat(time: &DateTime<Utc>) -> String {
    let precision = if time.timestamp_subsec_nanos() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}
