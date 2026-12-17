//! The Telegram adapter (`src/gobby/communications/adapters/telegram.py`): connect, poll or
//! read a pushed update, acknowledge it and send text. Nothing calls it yet.

use std::path::Path;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, InboundAttachment, InboundDelivery, InboundMessage,
    OutboundMessage, SecretLookup,
};
use crate::model::ChannelConfig;

/// Where every Telegram Bot API call goes.
pub const TELEGRAM_API_ROOT: &str = "https://api.telegram.org";

/// Stores configuration values the adapter changes, such as the poll offset (Python's
/// `_update_channel_config`).
pub trait ChannelConfigWriter: Send + Sync {
    /// Merges `values` into the stored configuration of channel `channel_id`.
    fn update<'a>(
        &'a self,
        channel_id: Uuid,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>>;
}

/// One configured Telegram channel.
pub struct TelegramAdapter {
    api_root: String,
    writer: Arc<dyn ChannelConfigWriter>,
}

impl TelegramAdapter {
    pub fn new(writer: Arc<dyn ChannelConfigWriter>) -> Self {
        Self::with_api_root(TELEGRAM_API_ROOT, writer)
    }

    /// An adapter that calls `api_root` in place of Telegram, for tests. Channel
    /// configuration cannot choose it.
    #[doc(hidden)]
    pub fn with_api_root(api_root: &str, writer: Arc<dyn ChannelConfigWriter>) -> Self {
        Self {
            api_root: api_root.to_owned(),
            writer,
        }
    }
}

impl ChannelAdapter for TelegramAdapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        let _ = (channel, secrets, &self.api_root, &self.writer);
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        let _ = delivery;
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        let _ = stored;
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        let _ = message;
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        file: &'a Path,
    ) -> AdapterCall<'a, Option<String>> {
        let _ = (message, file);
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
    ) -> AdapterCall<'a, ()> {
        let _ = (attachment, into);
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}
