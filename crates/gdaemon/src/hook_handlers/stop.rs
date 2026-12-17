use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn stop(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Stop))
}

pub async fn interrupt(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::Interrupt))
}

pub async fn stop_failure(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::StopFailure))
}

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;
