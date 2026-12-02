//! Stored session fields and transport projections.

use chrono::{DateTime, Utc};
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
    pub message_count: i32,
    pub turn_count: i32,
    pub tool_call_count: i32,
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
    pub terminal_context: Option<Map<String, Value>>,
    pub had_edits: bool,
    pub chat_mode: String,
    pub message_count: i32,
    pub turn_count: i32,
    pub tool_call_count: i32,
    pub last_assistant_content: Option<String>,
    pub approved_tools_json: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_line: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
