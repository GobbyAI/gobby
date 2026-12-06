//! Agent hook payloads.

use serde::{Deserialize, Serialize};

use super::{HookInput, HookOutput, JsonFields, nonempty_input_string, optional_input_string};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubagentStartInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub subagent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_type: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_transcript_path: Option<String>,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubagentStopInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub subagent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_id: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_type: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub agent_transcript_path: Option<String>,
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
pub struct TaskCreatedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub task_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub task_subject: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub task_description: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub teammate_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub team_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskCompletedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub task_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub task_subject: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub task_description: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub teammate_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub team_name: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TeammateIdleInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub teammate_name: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub team_name: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

aliased_output! {
    SubagentStartOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubagentStopOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskCreatedOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskCompletedOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TeammateIdleOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}
