//! Dormant daemon composition for the native communications owner.

use std::path::Path;
use std::sync::Arc;

use gobby_comms::inbound::{HubInboundSink, InboundComms};
use gobby_comms::polling::SinkError;
use gobby_comms::runtime::ActiveChannels;
use gobby_core::family::ConfigEpoch;
use tokio::sync::watch;

/// Preparation has no adapter or provider side effects.
pub struct CommsActivation {
    inbound: HubInboundSink,
}

impl CommsActivation {
    /// Prepare the native owner with the configured attachment root.
    pub fn prepare(
        _native_owner: bool,
        _files_home: &Path,
        _store: Arc<dyn InboundComms>,
        _channels: Arc<dyn ActiveChannels>,
        _config: watch::Receiver<ConfigEpoch>,
    ) -> Result<Option<Self>, SinkError> {
        // Until composition is wired, no owner can be prepared.
        Ok(None)
    }

    /// The inbound sink prepared with the configured file root.
    pub fn inbound(&self) -> &HubInboundSink {
        &self.inbound
    }
}
