//! The native polling manager: one background poll loop for each channel whose platform the
//! daemon pulls from. It ports Python's `PollingManager`
//! (`src/gobby/communications/polling.py:23-152`).
//!
//! Python's manager polls every channel until COMMS-2 activates, so nothing starts a loop
//! here yet. Storage, routing and the operator drain stay behind [`InboundSink`] until their
//! pair lands.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::route_family::BoxFut;

use crate::adapter::{ChannelAdapter, InboundMessage};
use crate::runtime::RetryPolicy;

/// The poll interval of a channel that sets none (`polling.py:26`).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Why the sink could not take a poll's messages. The poll loop logs its text, so the text
/// never carries message content or a credential.
pub type SinkError = Box<dyn Error + Send + Sync>;

/// Where polled messages go (Python's `handle_inbound_messages` and
/// `drain_operator_messages`).
pub trait InboundSink: Send + Sync {
    /// Store and route one poll's messages. Answers the messages it stored, which the
    /// adapter then acknowledges.
    fn handle_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>>;

    /// A poll found nothing new: deliver what waits for the channel's operator.
    fn idle<'a>(&'a self, channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>>;
}

/// The channels' poll loops (RED skeleton: no loop runs).
pub struct PollingManager {
    _sink: Arc<dyn InboundSink>,
}

impl PollingManager {
    pub fn new(
        sink: Arc<dyn InboundSink>,
        _default_interval: Duration,
        _backoff: RetryPolicy,
    ) -> Self {
        Self { _sink: sink }
    }

    /// Start the channel's poll loop (RED skeleton: starts nothing).
    pub fn start_polling(
        &self,
        _channel_name: &str,
        _adapter: Arc<dyn ChannelAdapter>,
        _interval: Option<Duration>,
    ) -> bool {
        false
    }

    /// Stop the channel's poll loop (RED skeleton).
    pub async fn stop_polling(&self, _channel_name: &str) {}

    /// Stop every poll loop (RED skeleton).
    pub async fn stop_all(&self) {}

    /// Whether the channel's poll loop is running (RED skeleton: never).
    pub fn is_polling(&self, _channel_name: &str) -> bool {
        false
    }
}
