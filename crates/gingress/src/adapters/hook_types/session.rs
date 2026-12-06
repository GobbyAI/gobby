//! Session hook payloads.

use serde::{Deserialize, Serialize};

use super::{
    HookInput, HookOutput, JsonFields, SessionEndReason, SessionStartSource, boolean, input_string,
    nonempty_input_string, nonnegative_integer, optional_input_string,
    optional_nonnegative_integer, session_end_reason, session_start_source,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SetupInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub trigger: String,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionStartInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub transcript_path: Option<String>,
    #[serde(
        default = "default_sessionstart_source",
        deserialize_with = "session_start_source"
    )]
    pub source: SessionStartSource,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub cwd: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

fn default_sessionstart_source() -> SessionStartSource {
    SessionStartSource::Startup
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionEndInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(
        default = "default_sessionend_reason",
        deserialize_with = "session_end_reason"
    )]
    pub reason: SessionEndReason,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

fn default_sessionend_reason() -> SessionEndReason {
    SessionEndReason::Other
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserPromptSubmitInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "input_string")]
    pub prompt_text: String,
    #[serde(default, deserialize_with = "optional_nonnegative_integer")]
    pub estimated_tokens: Option<i64>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserPromptExpansionInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub expansion_type: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub command_name: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub command_args: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub command_source: Option<String>,
    #[serde(deserialize_with = "input_string")]
    pub prompt: String,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MessageDisplayInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub turn_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub message_id: String,
    #[serde(deserialize_with = "nonnegative_integer")]
    pub index: i64,
    #[serde(deserialize_with = "boolean")]
    pub r#final: bool,
    #[serde(deserialize_with = "input_string")]
    pub delta: String,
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
    SetupOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

aliased_output! {
    SessionStartOutput {
        #[serde(default)]
        context: JsonFields,
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionEndOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

aliased_output! {
    UserPromptSubmitOutput {
        #[serde(default = "default_userpromptsubmit_allowed", deserialize_with = "boolean")]
        allowed: bool,
        #[serde(default)]
        block_message: Option<String>,
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

fn default_userpromptsubmit_allowed() -> bool {
    true
}

aliased_output! {
    UserPromptExpansionOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

aliased_output! {
    MessageDisplayOutput {
        #[serde(rename = "displayContent", default)]
        display_content: Option<String>,
    }
    "displayContent" => display_content,
}
