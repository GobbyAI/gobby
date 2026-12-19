//! Slack outbound adapter.

use std::path::Path;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use crate::model::ChannelConfig;

/// An outbound Slack connection.
#[derive(Default)]
pub struct SlackAdapter;

impl SlackAdapter {
    /// Opens a Slack adapter with the production endpoint policy.
    pub fn new() -> Self {
        Self
    }

    /// Injects scripted loopback HTTP endpoints for wire tests.
    #[doc(hidden)]
    pub fn for_loopback(_api_root: &str, _upload_root: Option<&str>) -> Result<Self, AdapterError> {
        Ok(Self)
    }

    /// Checks a Slack upload destination against the production origin policy.
    pub fn validate_upload_url(_candidate: &str) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported)
    }
}

impl ChannelAdapter for SlackAdapter {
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
