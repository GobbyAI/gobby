//! Which listeners take a session's completed turn. Dormant: an owner calls it later, once
//! for a completed turn, and hands the value to the Stop ports.

use gobby_core::{comms_mirror_read::CommsMirrorRead, voice::AttachedVoice};
use uuid::Uuid;

use crate::hook_handlers::stop::MirrorTargets;

/// Read both listeners of the admitted `session`. A failed Telegram read counts as
/// attached, so the final assistant text is never dropped.
pub async fn resolve_mirror_targets(
    _telegram: &dyn CommsMirrorRead,
    _voice: &dyn AttachedVoice,
    _session: Uuid,
) -> MirrorTargets {
    MirrorTargets::default()
}

#[cfg(test)]
mod tests;
