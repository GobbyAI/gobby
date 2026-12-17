//! Dormant owner for an admitted Droid compact SessionStart.

use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_workflows::event::{HookEvent, HookEventType};
use uuid::Uuid;

use super::unavailable;

/// The authenticated caller or launch witness resolved the canonical row.
/// Values selected solely by reported IDs do not constitute a witness.
#[derive(Clone, Copy)]
pub struct DroidCompactWitness<'a> {
    pub session_id: Uuid,
    pub previous_external_id: &'a str,
}

/// Values supplied by the admission and transcript owners for one delivery.
pub struct DroidCompactStart<'a> {
    pub scope: HookMutationScope,
    pub witness: Option<DroidCompactWitness<'a>>,
    pub accepted_transcript_path: Option<&'a str>,
}

/// Returns whether the canonical session accepted the compact transition.
pub async fn droid_compact_start(
    _event: &HookEvent,
    _input: DroidCompactStart<'_>,
    _pool: &Pool,
    _rows: &HookRows<'_>,
) -> Result<bool, HandlerError> {
    Err(unavailable(HookEventType::SessionStart))
}

#[cfg(test)]
#[path = "droid_compact_start/tests.rs"]
mod tests;
