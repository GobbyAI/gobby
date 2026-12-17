use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

use super::unavailable;

pub async fn worktree_create(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::WorktreeCreate))
}

pub async fn worktree_remove(_event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::WorktreeRemove))
}

#[cfg(test)]
#[path = "worktree/tests.rs"]
mod tests;
