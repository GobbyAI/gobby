use gobby_comms::inbound::{InboundCall, InboundComms};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::telegram_decisions::{accept_decision_callback, settle_decision_callback};
use uuid::Uuid;

use super::{TELEGRAM, TelegramComms, TelegramPublisher};

impl TelegramComms {
    pub(in crate::comms_activation) fn settle_callback<'a>(
        &'a self,
        actions: &'a dyn InboundComms,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        let Some(context) = self
            .context
            .as_ref()
            .filter(|_| channel.channel_type == TELEGRAM)
        else {
            return actions.settle_callback(channel, message);
        };
        let Some(publisher) = self.publisher.pin(channel.id) else {
            return Box::pin(async { Ok(false) });
        };
        Box::pin(async move {
            Ok(settle_decision_callback(context, channel, Some(&publisher), message).await?)
        })
    }

    pub(in crate::comms_activation) fn accept_callback<'a>(
        &'a self,
        actions: &'a dyn InboundComms,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        let Some(context) = self
            .context
            .as_ref()
            .filter(|_| channel.channel_type == TELEGRAM)
        else {
            return actions.accept_callback(channel, message);
        };
        let Some(publisher) = self.publisher.pin(channel.id) else {
            return Box::pin(async { Ok(None) });
        };
        Box::pin(
            async move { Ok(accept_decision_callback(context, Some(&publisher), message).await?) },
        )
    }
}

impl TelegramPublisher {
    fn pin(&self, id: Uuid) -> Option<Self> {
        Some(Self {
            pinned: Some(self.select(id)?),
            ..self.clone()
        })
    }
}
