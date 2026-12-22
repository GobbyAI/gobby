use gobby_core::comms_mirror_read::{CommsMirrorRead, Read, TranscriptDelivery, Unbound};

use super::NativeOperator;

impl CommsMirrorRead for NativeOperator {
    fn has_transcript_mirror_attachment<'a>(&'a self, session_id: &'a str) -> Read<'a, bool> {
        Unbound.has_transcript_mirror_attachment(session_id)
    }

    fn transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        Unbound.transcript_delivery(session_id, message_id)
    }
}
