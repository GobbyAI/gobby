//! Which listeners take a session's completed turn. Dormant: an owner calls it later, once
//! for a completed turn, and hands the value to the Stop ports.

use gobby_core::{comms_mirror_read::CommsMirrorRead, voice::AttachedVoice};
use uuid::Uuid;

use crate::hook_handlers::stop::MirrorTargets;

/// Read both listeners of the admitted `session`. A failed Telegram read counts as
/// attached, so the final assistant text is never dropped.
pub async fn resolve_mirror_targets(
    telegram: &dyn CommsMirrorRead,
    voice: &dyn AttachedVoice,
    session: Uuid,
) -> MirrorTargets {
    let session = session.to_string();
    MirrorTargets {
        telegram: telegram
            .has_transcript_mirror_attachment(&session)
            .await
            .unwrap_or(true),
        voice: voice.is_voice_mode(&session),
    }
}

#[cfg(test)]
mod tests;
