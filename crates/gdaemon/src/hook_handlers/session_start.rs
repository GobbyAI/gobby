use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub mod admission;
pub mod materialize;
pub mod response;
pub mod terminal_owner;

pub async fn session_start(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::SessionStart))
}

#[cfg(test)]
#[path = "session_start/tests.rs"]
mod tests;
