use gobby_comms::runtime::ActiveChannels;
use gobby_core::comms_mirror_read::{
    CommsMirrorRead, CommsReadError, Read, TranscriptDelivery, Unbound,
};
use uuid::Uuid;

use super::NativeOperator;

impl CommsMirrorRead for NativeOperator {
    fn has_transcript_mirror_attachment<'a>(&'a self, session_id: &'a str) -> Read<'a, bool> {
        Box::pin(async move {
            let Ok(session) = Uuid::parse_str(session_id) else {
                return Ok(false);
            };
            let runtime = self
                .store
                .runtime()
                .ok_or(CommsReadError::SeamUnavailable)?;
            let mut failed = false;
            for active in runtime.active_channels() {
                let channel = active.config;
                if !channel.enabled || channel.channel_type != "telegram" {
                    continue;
                }
                match self
                    .bindings
                    .attached_destination(channel.id, session)
                    .await
                {
                    Ok(Some(_)) => return Ok(true),
                    Ok(None) => {}
                    Err(_) => failed = true,
                }
            }
            if failed {
                return Err(CommsReadError::Failed("attachment lookup failed".into()));
            }
            Ok(false)
        })
    }

    fn transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        Unbound.transcript_delivery(session_id, message_id)
    }
}
