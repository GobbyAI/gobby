use serde_json::{Value, json};

use super::{HubInboundSink, STORAGE_UNAVAILABLE};
use crate::adapter::InboundMessage;
use crate::inbound_access::{
    allowed_senders, evaluate_group_message, is_deliberate_start, is_telegram_dm,
    telegram_dm_sender,
};
use crate::model::ChannelConfig;
use crate::polling::SinkError;

impl HubInboundSink {
    pub(super) async fn admit(
        &self,
        channel: &mut ChannelConfig,
        message: &mut InboundMessage,
    ) -> Result<bool, SinkError> {
        if channel.channel_type != "telegram" {
            return Ok(true);
        }
        let group = evaluate_group_message(&channel.config_json, message);
        if group.is_group {
            if group.authorized {
                message
                    .metadata
                    .insert("passive_context".into(), Value::Bool(!group.should_respond));
            }
            return Ok(group.authorized);
        }
        if !is_telegram_dm(channel, message) {
            return Ok(true);
        }
        let Some(sender) = telegram_dm_sender(channel, message) else {
            return Ok(false);
        };
        let allowed = allowed_senders(&channel.config_json);
        if allowed.contains(sender) || allowed.contains("*") {
            return Ok(true);
        }
        if !allowed.is_empty() || !is_deliberate_start(&message.content) {
            return Ok(false);
        }

        let _guard = self.binding_lock(channel.id).await;
        let mut current = self
            .comms
            .channel(&channel.name)
            .await?
            .filter(|current| current.id == channel.id && current.enabled)
            .ok_or(STORAGE_UNAVAILABLE)?;
        let allowed = allowed_senders(&current.config_json);
        if !allowed.is_empty() {
            *channel = current;
            return Ok(allowed.contains(sender) || allowed.contains("*"));
        }
        self.comms.bind_first_sender(channel.id, sender).await?;
        current
            .config_json
            .insert("allow_from".into(), json!([sender]));
        *channel = current;
        message
            .metadata
            .insert("telegram_first_contact_bound".into(), Value::Bool(true));
        Ok(true)
    }
}
