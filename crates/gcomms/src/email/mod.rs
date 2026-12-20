//! Outbound email adapter on the communications runtime seam.

use std::path::Path;

use gobby_core::family::ConfigEpoch;
use tokio::sync::watch;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use crate::model::ChannelConfig;

pub struct EmailAdapter;

impl EmailAdapter {
    pub fn new(_config: watch::Receiver<ConfigEpoch>) -> Self {
        Self
    }
}

impl ChannelAdapter for EmailAdapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn inbound<'a>(
        &'a self,
        _delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn outbound<'a>(&'a self, _message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn send_attachment<'a>(
        &'a self,
        _message: &'a OutboundMessage,
        _attachment: &'a OutboundAttachment,
        _file: &'a Path,
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _attachment: &'a InboundAttachment,
        _into: &'a Path,
        _max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

#[cfg(test)]
mod test_smtp;
#[cfg(test)]
mod tests;
