use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn before_tool(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::BeforeTool))
}

pub async fn after_tool(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::AfterTool))
}

#[cfg(test)]
#[path = "tool/tests.rs"]
mod tests;
