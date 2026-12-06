//! The hook type selects exactly one input and output schema.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{agent, environment, interactive, lifecycle, session, tool};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnknownHookType;

impl fmt::Display for UnknownHookType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("unknown hook payload type")
    }
}

impl std::error::Error for UnknownHookType {}

macro_rules! payload_families {
    ($(($kind:ident, $wire:literal, $input:path, $output:path)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
        pub enum HookType {
            $(#[serde(rename = $wire)] $kind),+
        }

        impl HookType {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$kind => $wire),+ }
            }
        }

        impl FromStr for HookType {
            type Err = UnknownHookType;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($wire => Ok(Self::$kind)),+,
                    _ => Err(UnknownHookType),
                }
            }
        }

        #[derive(Clone, Debug, Serialize)]
        #[serde(untagged)]
        pub enum HookInputPayload { $($kind($input)),+ }

        #[derive(Clone, Debug, Serialize)]
        #[serde(untagged)]
        pub enum HookOutputPayload { $($kind($output)),+ }

        pub fn parse_input(kind: HookType, payload: &Value) -> serde_json::Result<HookInputPayload> {
            match kind {
                $(HookType::$kind => <$input>::deserialize(payload).map(HookInputPayload::$kind)),+
            }
        }

        pub fn parse_output(kind: HookType, payload: &Value) -> serde_json::Result<HookOutputPayload> {
            match kind {
                $(HookType::$kind => <$output>::deserialize(payload).map(HookOutputPayload::$kind)),+
            }
        }
    };
}

payload_families! {
    (Setup, "setup", session::SetupInput, session::SetupOutput),
    (SessionStart, "session-start", session::SessionStartInput, session::SessionStartOutput),
    (SessionEnd, "session-end", session::SessionEndInput, session::SessionEndOutput),
    (UserPromptSubmit, "user-prompt-submit", session::UserPromptSubmitInput, session::UserPromptSubmitOutput),
    (UserPromptExpansion, "user-prompt-expansion", session::UserPromptExpansionInput, session::UserPromptExpansionOutput),
    (PreToolUse, "pre-tool-use", tool::PreToolUseInput, tool::PreToolUseOutput),
    (PostToolUse, "post-tool-use", tool::PostToolUseInput, tool::PostToolUseOutput),
    (PostToolUseFailure, "post-tool-use-failure", tool::PostToolUseFailureInput, tool::PostToolUseFailureOutput),
    (PostToolBatch, "post-tool-batch", tool::PostToolBatchInput, tool::PostToolBatchOutput),
    (PreCompact, "pre-compact", lifecycle::PreCompactInput, lifecycle::PreCompactOutput),
    (PostCompact, "post-compact", lifecycle::PostCompactInput, lifecycle::PostCompactOutput),
    (Stop, "stop", lifecycle::StopInput, lifecycle::StopOutput),
    (Interrupt, "interrupt", lifecycle::InterruptInput, lifecycle::InterruptOutput),
    (StopFailure, "stop-failure", lifecycle::StopFailureInput, lifecycle::StopFailureOutput),
    (SubagentStart, "subagent-start", agent::SubagentStartInput, agent::SubagentStartOutput),
    (SubagentStop, "subagent-stop", agent::SubagentStopInput, agent::SubagentStopOutput),
    (TaskCreated, "task-created", agent::TaskCreatedInput, agent::TaskCreatedOutput),
    (TaskCompleted, "task-completed", agent::TaskCompletedInput, agent::TaskCompletedOutput),
    (TeammateIdle, "teammate-idle", agent::TeammateIdleInput, agent::TeammateIdleOutput),
    (Notification, "notification", environment::NotificationInput, environment::NotificationOutput),
    (MessageDisplay, "message-display", session::MessageDisplayInput, session::MessageDisplayOutput),
    (DirectoryAdded, "directory-added", environment::DirectoryAddedInput, environment::DirectoryAddedOutput),
    (InstructionsLoaded, "instructions-loaded", environment::InstructionsLoadedInput, environment::InstructionsLoadedOutput),
    (ConfigChange, "config-change", environment::ConfigChangeInput, environment::ConfigChangeOutput),
    (CwdChanged, "cwd-changed", environment::CwdChangedInput, environment::CwdChangedOutput),
    (FileChanged, "file-changed", environment::FileChangedInput, environment::FileChangedOutput),
    (WorktreeCreate, "worktree-create", environment::WorktreeCreateInput, environment::WorktreeCreateOutput),
    (WorktreeRemove, "worktree-remove", environment::WorktreeRemoveInput, environment::WorktreeRemoveOutput),
    (Elicitation, "elicitation", interactive::ElicitationInput, interactive::ElicitationOutput),
    (ElicitationResult, "elicitation-result", interactive::ElicitationResultInput, interactive::ElicitationResultOutput),
    (BeforeModel, "before-model", interactive::BeforeModelInput, interactive::BeforeModelOutput),
    (AfterModel, "after-model", interactive::AfterModelInput, interactive::AfterModelOutput),
    (PreModelSwitch, "pre-model-switch", environment::PreModelSwitchInput, environment::PreModelSwitchOutput),
    (PostModelSwitch, "post-model-switch", environment::PostModelSwitchInput, environment::PostModelSwitchOutput),
    (PermissionRequest, "permission-request", interactive::PermissionRequestInput, interactive::PermissionRequestOutput),
    (PermissionDenied, "permission-denied", interactive::PermissionDeniedInput, interactive::PermissionDeniedOutput),
}
