//! Tool hook payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    HookInput, JsonFields, nonempty_input_string, nonempty_string, optional_boolean,
    optional_input_string,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreToolUseInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub transcript_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub scratchpad_dir: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub prompt_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub permission_mode: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_type: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub effort: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostToolUseInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub transcript_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub scratchpad_dir: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub prompt_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub permission_mode: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_type: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub effort: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostToolUseFailureInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub tool_use_id: Option<String>,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub error: String,
    #[serde(default, deserialize_with = "optional_boolean")]
    pub is_interrupt: Option<bool>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostToolBatchInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolBatchCall>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub transcript_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub permission_mode: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

aliased_output! {
    PreToolUseOutput {
        #[serde(default)]
        items: Vec<ContextItem>,
        #[serde(rename = "permissionDecision", default)]
        permission_decision: Option<String>,
        #[serde(rename = "permissionDecisionReason", default)]
        permission_decision_reason: Option<String>,
        #[serde(rename = "updatedInput", default)]
        updated_input: Option<JsonFields>,
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "permissionDecision" => permission_decision,
    "permissionDecisionReason" => permission_decision_reason,
    "updatedInput" => updated_input,
    "additionalContext" => additional_context,
}

aliased_output! {
    PostToolUseOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

aliased_output! {
    PostToolUseFailureOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

aliased_output! {
    PostToolBatchOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ContextItem {
    #[serde(deserialize_with = "nonempty_string")]
    pub r#type: String,
    #[serde(deserialize_with = "nonempty_string")]
    pub content: String,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(flatten)]
    pub extra: JsonFields,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolBatchCall {
    #[serde(deserialize_with = "nonempty_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(deserialize_with = "nonempty_string")]
    pub tool_use_id: String,
    pub tool_response: Value,
    #[serde(flatten)]
    pub extra: JsonFields,
}
