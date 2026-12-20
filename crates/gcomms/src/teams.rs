//! Dormant Bot Framework adapter.

use std::net::SocketAddr;
use std::path::Path;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use crate::model::ChannelConfig;

/// One Teams channel connection.
#[derive(Default)]
pub struct TeamsAdapter;

impl TeamsAdapter {
    pub fn new() -> Self {
        Self
    }

    /// Supplies scripted endpoints for in-process adapter tests.
    #[doc(hidden)]
    pub fn for_loopback(
        oauth: SocketAddr,
        connector: SocketAddr,
        _service_root: &str,
    ) -> Result<Self, AdapterError> {
        if !oauth.ip().is_loopback() || !connector.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Teams endpoints must be loopback".into(),
            ));
        }
        Ok(Self)
    }
}

impl ChannelAdapter for TeamsAdapter {
    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(
        &'a self,
        _delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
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
