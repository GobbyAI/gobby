//! Environment hook payloads.

use serde::{Deserialize, Serialize};

use super::{
    HookInput, HookOutput, JsonFields, NotificationSeverity, input_strings, nonempty_input_string,
    optional_input_string,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NotificationInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub notification_type: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub message: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub title: Option<String>,
    #[serde(default = "default_notification_severity")]
    pub severity: NotificationSeverity,
    #[serde(default)]
    pub metadata: JsonFields,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

fn default_notification_severity() -> NotificationSeverity {
    NotificationSeverity::Info
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DirectoryAddedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub directory: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub source: String,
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
pub struct InstructionsLoadedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub file_path: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub memory_type: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub load_reason: String,
    #[serde(default, deserialize_with = "input_strings")]
    pub globs: Vec<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub trigger_file_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub parent_file_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConfigChangeInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub source: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub file_path: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CwdChangedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub old_cwd: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub new_cwd: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FileChangedInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub file_path: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub event: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorktreeCreateInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub name: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorktreeRemoveInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub worktree_path: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreModelSwitchInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub from_model: Option<String>,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub to_model: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub requested_model: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub source: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostModelSwitchInput {
    #[serde(deserialize_with = "nonempty_input_string")]
    pub external_id: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub from_model: Option<String>,
    #[serde(deserialize_with = "nonempty_input_string")]
    pub to_model: String,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub requested_model: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub source: Option<String>,
    #[serde(default, deserialize_with = "optional_input_string")]
    pub machine_id: Option<String>,
    #[serde(flatten)]
    pub base: HookInput,
}

aliased_output! {
    NotificationOutput {
        #[serde(rename = "additionalContext", default)]
        additional_context: Option<String>,
    }
    "additionalContext" => additional_context,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DirectoryAddedOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InstructionsLoadedOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConfigChangeOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

aliased_output! {
    CwdChangedOutput {
        #[serde(rename = "watchPaths", default)]
        watch_paths: Option<Vec<String>>,
    }
    "watchPaths" => watch_paths,
}

aliased_output! {
    FileChangedOutput {
        #[serde(rename = "watchPaths", default)]
        watch_paths: Option<Vec<String>>,
    }
    "watchPaths" => watch_paths,
}

aliased_output! {
    WorktreeCreateOutput {
        #[serde(rename = "worktreePath", default)]
        worktree_path: Option<String>,
    }
    "worktreePath" => worktree_path,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorktreeRemoveOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreModelSwitchOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PostModelSwitchOutput {
    #[serde(flatten)]
    pub base: HookOutput,
}
