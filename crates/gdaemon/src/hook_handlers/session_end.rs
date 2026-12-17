use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn session_end(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::SessionEnd))
}

#[cfg(test)]
#[path = "session_end/tests.rs"]
mod tests;
