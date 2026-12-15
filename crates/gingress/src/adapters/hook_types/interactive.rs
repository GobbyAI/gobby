//! Interactive hook payloads.

use serde::{Deserialize, Serialize};

use super::{
    ElicitationAction, HookInput, HookOutput, JsonFields, boolean, nonempty_input_string,
    optional_input_string,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ElicitationInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub mcp_server_name: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub message: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub mode: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub elicitation_id: Option<String>,
    #[serde(default)]
    pub requested_schema: Option<JsonFields>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ElicitationResultInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub mcp_server_name: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub action: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub mode: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub elicitation_id: Option<String>,
    #[serde(default)]
    pub content: Option<JsonFields>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BeforeModelInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub model_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AfterModelInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub model_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub response: Option<String>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PermissionRequestInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(default)]
    pub permission_suggestions: Vec<JsonFields>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PermissionDeniedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub tool_use_id: Option<String>,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub reason: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

aliased_output! {
    ElicitationOutput {
        #[serde(default)]
        action: Option<ElicitationAction>,
        #[serde(default)]
        content: Option<JsonFields>,
        #[serde(rename = "errorMessage", default)]
        error_message: Option<String>,
    }
    "errorMessage" => error_message,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ElicitationResultOutput {
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub content: Option<JsonFields>,
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BeforeModelOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AfterModelOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

aliased_output! {
    PermissionRequestOutput {
        #[serde(rename = "decision", default)]
        decision_payload: Option<JsonFields>,
    }
    "decision" => decision_payload,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PermissionDeniedOutput {
    #[serde(default, deserialize_with = "boolean")]
    pub retry: bool,
    #[serde(flatten)]
    pub base: HookOutput,
}
