//! The dormant native owner of stored channels, their secrets and their adapters. Only its
//! construction exists so far.

use std::sync::Arc;

use gobby_comms::channels::CommsChannels;
use gobby_comms::runtime::ChannelRuntime;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::secrets::SecretStore;
use uuid::Uuid;

/// The transaction lock key that every channel add and every channel update takes first.
pub const CHANNEL_CONFIG_LOCK: &str = "comms_channel_config";

/// What the owner works with.
pub struct NativeChannelParts {
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    pub secrets: Arc<SecretStore>,
    pub runtime: ChannelRuntime,
}

pub struct NativeChannels;

impl NativeChannels {
    pub fn new(_: NativeChannelParts) -> Self {
        Self
    }
}

impl CommsChannels for NativeChannels {}
