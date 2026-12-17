use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn setup(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Setup))
}

pub async fn user_prompt_expansion(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::UserPromptExpansion))
}

pub async fn post_tool_batch(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PostToolBatch))
}

pub async fn notification(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Notification))
}

pub async fn message_display(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::MessageDisplay))
}

pub async fn directory_added(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::DirectoryAdded))
}

pub async fn before_tool_selection(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::BeforeToolSelection))
}

pub async fn before_model(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::BeforeModel))
}

pub async fn after_model(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::AfterModel))
}

pub async fn pre_model_switch(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PreModelSwitch))
}

pub async fn post_model_switch(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PostModelSwitch))
}

pub async fn permission_request(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PermissionRequest))
}

pub async fn permission_denied(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PermissionDenied))
}

pub async fn task_created(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::TaskCreated))
}

pub async fn task_completed(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::TaskCompleted))
}

pub async fn teammate_idle(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::TeammateIdle))
}

pub async fn instructions_loaded(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::InstructionsLoaded))
}

pub async fn config_change(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::ConfigChange))
}

pub async fn cwd_changed(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::CwdChanged))
}

pub async fn file_changed(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::FileChanged))
}

pub async fn elicitation(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Elicitation))
}

pub async fn elicitation_result(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::ElicitationResult))
}

#[cfg(test)]
#[path = "observation/tests.rs"]
mod tests;
