//! Native inbound storage and routing. Runtime wiring is separate.

mod conversation;
pub mod files;

use std::path::Path;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::adapter::InboundMessage;
use crate::model::{ChannelConfig, CommsIdentity, CommsMessage};
use crate::polling::{InboundSink, SinkError};
use crate::runtime::ActiveChannels;
use crate::store::StoreError;
use crate::telegram_actions::ActionSession;
use files::StoredInboundAttachment;

pub type InboundCall<'a, T> = BoxFut<'a, Result<T, SinkError>>;

#[derive(Debug, Clone, PartialEq)]
pub struct InboundIdentity {
    pub identity: CommsIdentity,
    pub metadata: Map<String, Value>,
}

/// Durable communication operations and daemon-owned session services.
pub trait InboundComms: Send + Sync {
    fn channel<'a>(&'a self, name: &'a str) -> InboundCall<'a, Option<ChannelConfig>>;
    fn bind_first_sender<'a>(&'a self, channel: Uuid, sender: &'a str) -> InboundCall<'a, ()>;
    fn message_by_key<'a>(
        &'a self,
        channel: Uuid,
        destination: &'a str,
        platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>>;
    fn identity<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
    ) -> InboundCall<'a, Option<InboundIdentity>>;
    fn upsert_identity(&self, identity: InboundIdentity) -> InboundCall<'_, Uuid>;
    fn session(&self, id: Uuid) -> InboundCall<'_, Option<ActionSession>>;
    fn register_session<'a>(&'a self, external_id: &'a str) -> InboundCall<'a, Uuid>;
    fn attached_session<'a>(
        &'a self,
        channel: Uuid,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Uuid>>;
    fn track_thread<'a>(
        &'a self,
        channel: Uuid,
        session: Uuid,
        thread: &'a str,
    ) -> InboundCall<'a, ()>;
    /// An empty result is an insert conflict and leaves attachments uncommitted.
    fn insert<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachments: &'a [StoredInboundAttachment],
    ) -> InboundCall<'a, Option<CommsMessage>>;
    fn settle_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool>;
    fn accept_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>>;
    fn handle_session_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool>;
    fn emit_message_received<'a>(&'a self, message: &'a CommsMessage) -> InboundCall<'a, ()>;
}

pub struct HubInboundSink;

/// Insert the parent and all admitted attachments in the caller's transaction.
pub async fn insert_with_attachments(
    _tx: &gobby_core::postgres_pool::Transaction<'_>,
    _machine_id: Uuid,
    _message: &CommsMessage,
    _attachments: &[StoredInboundAttachment],
) -> Result<Option<CommsMessage>, StoreError> {
    Err(StoreError::Insert)
}

impl HubInboundSink {
    pub fn new(
        _comms: Arc<dyn InboundComms>,
        _channels: Arc<dyn ActiveChannels>,
        _config: watch::Receiver<ConfigEpoch>,
        _files_home: &Path,
    ) -> Result<Self, SinkError> {
        Ok(Self)
    }
}

impl InboundSink for HubInboundSink {
    fn handle_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        _messages: Vec<InboundMessage>,
    ) -> InboundCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Err("inbound storage unavailable".into()) })
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
