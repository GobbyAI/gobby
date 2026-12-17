//! Dormant PreCompact attention producer.

use std::future::Future;

use gobby_ingress::{seams::HandlerError, sessions::lookup::BoundSession};
use gobby_workflows::event::HookEventType;

/// Report that a locally admitted session is compacting.
pub async fn write_pre_compact_attention<F>(
    _event_type: HookEventType,
    _binding: Option<&BoundSession>,
    _hub_machine: &str,
    _write: impl FnOnce(String, &'static str, u64) -> F,
) -> Result<(), HandlerError>
where
    F: Future<Output = Result<(), HandlerError>>,
{
    Ok(())
}

#[cfg(test)]
mod tests;
