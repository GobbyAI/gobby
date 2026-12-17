use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn pre_compact(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PreCompact))
}

pub async fn post_compact(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PostCompact))
}

#[cfg(test)]
#[path = "compaction/tests.rs"]
mod tests;
