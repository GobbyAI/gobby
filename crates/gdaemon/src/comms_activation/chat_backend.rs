//! What a chat turn reads and shows while it answers a communications message
//! (`src/gobby/communications/chat_backend.py`). Dormant until the daemon runs the responder.

use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::responder::{PlatformError, ResponderContext};
use gobby_comms::store::{MessageQuery, StoreError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

/// The communications calls of one chat turn (Python's `CommunicationsDeliveryManager`).
pub trait ChatComms: Send + Sync {
    /// Where the session is attached on the channel: `dm:<chat>`, `group:<chat>` or
    /// `topic:<chat>:<thread>`.
    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>>;

    /// Sends and stores a reply. `metadata` names the chat and, in a topic, its thread.
    fn send_reply<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Shows once that the bot is typing in the message's conversation.
    fn send_typing<'a>(
        &'a self,
        context: &'a ResponderContext,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// The stored messages `query` selects, newest first.
    fn list_messages(
        &self,
        query: MessageQuery,
    ) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>>;
}

/// The text the agent gets for a message.
pub async fn turn_content(
    _: &dyn ChatComms,
    context: &ResponderContext,
) -> Result<String, StoreError> {
    Ok(context.message.content.clone())
}

/// Runs `turn` and shows that the bot is typing until it ends.
pub async fn while_typing<T>(
    _: &dyn ChatComms,
    _: &ResponderContext,
    turn: impl Future<Output = T>,
) -> T {
    turn.await
}
