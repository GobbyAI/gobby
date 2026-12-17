//! Dormant native event bodies for the hook dispatch seam.

use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEventType;

pub mod agent;
pub mod compaction;
pub mod observation;
pub mod session_end;
pub mod session_start;
#[cfg(test)]
mod shell_receipts;
pub mod stop;
pub mod tool;
pub mod worktree;

fn unavailable(event: HookEventType) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("native hook handler unavailable for {}", event.as_str()),
    }
}

#[cfg(test)]
mod test_support;
