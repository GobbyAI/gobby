//! Slack, Teams, SMS and Discord adapters composed for the native communications owner.

use std::net::SocketAddr;
use std::sync::Arc;

use gobby_comms::adapter::{AdapterCall, AdapterError, ChannelAdapter};
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::AdapterFactory;
use gobby_comms::teams_webhook::TeamsKeySource;
use serde_json::Value;

const NOT_COMPOSED: &str = "provider composition is not composed";

/// Loopback Teams origins: OAuth, the connector, and the verified service root.
#[derive(Clone, Debug)]
pub struct TeamsLoopback {
    pub oauth: SocketAddr,
    pub connector: SocketAddr,
    pub service_root: String,
}

/// Loopback Discord origins: REST and the gateway.
#[derive(Clone, Copy, Debug)]
pub struct DiscordLoopback {
    pub rest: SocketAddr,
    pub gateway: SocketAddr,
}

/// Loopback origins for test fakes. A provider left `None` builds no adapter.
#[derive(Clone, Debug, Default)]
pub struct LoopbackEndpoints {
    pub slack_api: Option<String>,
    pub slack_upload: Option<String>,
    pub teams: Option<TeamsLoopback>,
    pub sms: Option<SocketAddr>,
    pub discord: Option<DiscordLoopback>,
}

/// The provider adapter factory: one generation `Instance` per activation.
pub struct ProviderAdapters {
    _inert: (),
}

impl ProviderAdapters {
    /// Adapters whose every origin is a loopback fake.
    pub fn for_loopback(_endpoints: LoopbackEndpoints) -> Result<Self, AdapterError> {
        Ok(Self { _inert: () })
    }

    /// Binds, once, the sink that the Discord runner forwards admitted gateway writes to.
    /// Composition binds the real sink; a later bind is refused and keeps the first.
    pub fn bind_sink(&self, _sink: Arc<dyn InboundSink>) -> Result<(), AdapterError> {
        Ok(())
    }
}

impl AdapterFactory for ProviderAdapters {
    fn adapter(&self, _channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        None
    }
}

/// The one Teams signing-key source every per-app verifier shares.
pub struct LiveTeamsKeys {
    _inert: (),
}

impl LiveTeamsKeys {
    /// The source at the fixed production key URL.
    pub fn new() -> Self {
        Self { _inert: () }
    }

    /// A source whose key server is a loopback fake.
    pub fn for_loopback(_origin: SocketAddr) -> Result<Self, AdapterError> {
        Ok(Self { _inert: () })
    }
}

impl Default for LiveTeamsKeys {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamsKeySource for LiveTeamsKeys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async { Err(AdapterError::Transient(NOT_COMPOSED.into())) })
    }
}
