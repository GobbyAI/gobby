//! Lifecycle hook payloads.

use serde::{Deserialize, Serialize};

use super::{
    CompactTrigger, HookInput, HookOutput, JsonFields, nonempty_input_string, optional_input_string,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreCompactInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub transcript_path: String,
    #[serde(default = "default_precompact_trigger")]
    pub trigger: CompactTrigger,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub custom_instructions: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

fn default_precompact_trigger() -> CompactTrigger {
    CompactTrigger::Auto
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostCompactInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default = "default_postcompact_trigger")]
    pub trigger: CompactTrigger,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub compact_summary: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

fn default_postcompact_trigger() -> CompactTrigger {
    CompactTrigger::Auto
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StopInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub reason: Option<String>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InterruptInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub turn_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub transcript_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub cwd: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StopFailureInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub error: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub error_details: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub last_assistant_message: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreCompactOutput {
    #[serde(default)]
    pub summary: JsonFields,
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostCompactOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StopOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

aliased_output! {
    InterruptOutput {
        #[serde(rename = "systemMessage", default)]
        system_message: Option<String>,
    }
    "systemMessage" => system_message,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StopFailureOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}
