//! The one adapter contract every communications adapter implements (D28): connect,
//! inbound, outbound, attachments and identity. COMMS-2 implements it for each shipped
//! platform. Python's `BaseChannelAdapter` owns every live connection until then
//! (`src/gobby/communications/adapters/base.py:36`), so nothing here is called yet.
//!
//! Inbound covers both delivery shapes the contract must serve: a platform pushing to the
//! daemon (a webhook, a bridge or a gateway event) and the daemon pulling (polling). That
//! lets a bridge-delivered or polled platform such as iMessage, and Discord's gateway, be
//! added after 1.0 without a contract change.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use crate::model::ChannelConfig;
use crate::telegram_decisions::{EditError, StoredEdit};
use crate::webhook_ingress::VerifiedTeamsDelivery;

/// Why an adapter call did not complete. The text never carries a secret or message content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    /// The platform refused the channel's credentials or configuration.
    #[error("channel configuration refused: {0}")]
    Config(String),
    /// The platform answered with a failure that a retry would not cure.
    #[error("platform call failed: {0}")]
    Platform(String),
    /// The platform could not be reached, timed out, rate limited the call (429) or failed on
    /// its side (5xx): the failures Python's `_transient_init_failure` retries
    /// (`src/gobby/communications/lifecycle.py:49-66`).
    #[error("platform unavailable: {0}")]
    Transient(String),
    /// A verified push whose payload cannot be read (the `ValueError` of Python's
    /// `parse_webhook`). The platform need not send it again.
    #[error("malformed webhook payload")]
    Malformed,
    /// The adapter does not offer this operation (Python's `NotImplementedError`).
    #[error("operation not supported by this adapter")]
    Unsupported,
}

/// An adapter call.
pub type AdapterCall<'a, T> = BoxFut<'a, Result<T, AdapterError>>;

/// One fully rendered provider request. Only platform adapters construct these.
pub struct TranscriptPart(pub(crate) Value);

/// The exact ordered requests and effective options for one transcript delivery.
pub struct TranscriptRender {
    pub parts: Vec<TranscriptPart>,
    pub digest: [u8; 32],
    /// Null records an explicit absence of preview options.
    pub link_preview_options: Value,
}

/// Fixed reasons for ending a transcript part attempt.
#[derive(Debug)]
pub enum TranscriptSendError {
    Unavailable,
    RateLimited(Duration),
    Failed,
}

/// Publishes the wait from an adapter's rate-limited request.
pub type RateLimitSink = Arc<dyn Fn(Duration) + Send + Sync>;

#[derive(Default)]
pub(crate) struct RateLimitReporter(Mutex<Option<RateLimitSink>>);

impl RateLimitReporter {
    pub(crate) fn bind(&self, sink: RateLimitSink) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    pub(crate) fn report(&self, wait: Duration) {
        let sink = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink(wait);
        }
    }
}

/// Resolves a `$secret:<name>` reference in channel configuration (Python's `secret_resolver`).
pub trait SecretLookup: Send + Sync {
    /// The secret's value, or `None` when it is not stored.
    fn resolve(&self, name: &str) -> Option<String>;
}

/// How inbound traffic reached the daemon.
#[derive(Debug, Clone, Copy)]
pub enum InboundDelivery<'a> {
    /// The platform pushed it: a signed webhook, a bridge or a gateway event. The channel's
    /// ingress or the adapter verifies authenticity before the payload is parsed.
    Pushed {
        payload: &'a [u8],
        headers: &'a [(String, String)],
    },
    /// The daemon asks the platform for anything new.
    Poll,
}

/// The platform account behind a message. The communications core links it to a Gobby
/// identity; the adapter only reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformIdentity {
    pub platform_user_id: String,
    pub display_name: Option<String>,
}

/// A file an inbound message carries, for the core to download and store.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundAttachment {
    pub platform_file_id: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    /// What kind of media the platform called it, such as Telegram's `sticker_thumbnail`.
    pub media_type: Option<String>,
}

/// What an outbound file is: its name and MIME type.
#[derive(Clone, PartialEq, Eq)]
pub struct OutboundAttachment {
    pub filename: String,
    pub content_type: String,
    pub platform_url: Option<String>,
}

impl std::fmt::Debug for OutboundAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundAttachment")
            .field("filename", &self.filename)
            .field("content_type", &self.content_type)
            .finish()
    }
}

/// A downloaded inbound file: the name and type it was stored under (Telegram can rename a
/// sticker thumbnail), its size and the platform's own path for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedAttachment {
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub platform_path: String,
}

/// One inbound message as the platform delivered it.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundMessage {
    pub content: String,
    pub content_type: String,
    pub platform_message_id: Option<String>,
    pub platform_thread_id: Option<String>,
    pub platform_destination: String,
    pub sender: Option<PlatformIdentity>,
    pub attachments: Vec<InboundAttachment>,
    pub metadata: Map<String, Value>,
}

/// One outbound message to a platform destination.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboundMessage {
    pub platform_destination: String,
    pub content: String,
    pub content_type: String,
    pub platform_thread_id: Option<String>,
    /// The stored message's id (Python's `CommsMessage.id`); a send that names it may be
    /// sent again after a reset connection.
    pub id: Option<String>,
    /// The Gobby session the message belongs to (Python's `CommsMessage.session_id`).
    pub session_id: Option<String>,
    /// Python's `CommsMessage.metadata_json`: per-message options such as a sender label
    /// or a keyboard.
    pub metadata: Map<String, Value>,
}

/// A platform's adapter. One value serves one configured channel.
pub trait ChannelAdapter: Send + Sync {
    /// Bind the active channel's rate-limit sink if the transport reports HTTP 429s.
    fn bind_rate_limit(&self, _sink: RateLimitSink) {}

    /// Whether the platform pushes inbound messages to a webhook (Python's
    /// `supports_webhooks`).
    fn supports_webhooks(&self) -> bool;

    /// Whether the daemon can poll the platform for inbound messages (Python's
    /// `supports_polling`).
    fn supports_polling(&self) -> bool;

    /// Opens the platform connection with the channel's configuration
    /// (Python's `initialize`). It must finish within a deadline of its own: a deactivation
    /// or stop waits for a connect in flight.
    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()>;

    /// Opens a connection for the native daemon owner.
    fn connect_native<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        self.connect(channel, secrets)
    }

    /// Closes the connection (Python's `shutdown`). Like `connect`, it must finish within a
    /// deadline of its own.
    fn disconnect(&self) -> AdapterCall<'_, ()>;

    /// Reads inbound messages from a verified push or a poll. Ingress verifies the push before
    /// delivering it, or the adapter verifies the push before reading its payload.
    fn inbound<'a>(&'a self, delivery: InboundDelivery<'a>)
    -> AdapterCall<'a, Vec<InboundMessage>>;

    /// Reads a Teams Activity admitted by webhook ingress for its selected channel.
    /// Existing decoders keep receiving the original bytes and headers as a push.
    fn inbound_verified_teams<'a>(
        &'a self,
        delivery: VerifiedTeamsDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        self.inbound(delivery.into_pushed())
    }

    /// Confirms to the platform the polled messages the daemon stored, so it does not deliver
    /// them again (Python's `acknowledge_messages`).
    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()>;

    /// Sends a message; the platform's message id when it returns one.
    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>>;

    /// Renders a delivery without dispatching it. A saved null overrides live defaults.
    fn render_transcript(
        &self,
        _message: &OutboundMessage,
        _saved_previews: Option<&Value>,
    ) -> Result<TranscriptRender, TranscriptSendError> {
        Err(TranscriptSendError::Unavailable)
    }

    /// Makes exactly one request for an already rendered part.
    fn send_transcript_part<'a>(
        &'a self,
        _part: &'a TranscriptPart,
    ) -> BoxFut<'a, Result<String, TranscriptSendError>> {
        Box::pin(async { Err(TranscriptSendError::Unavailable) })
    }

    /// Shows once that the bot is typing in `conversation`, or in its `thread` (Python's
    /// `send_typing`).
    fn send_typing<'a>(
        &'a self,
        _conversation: &'a str,
        _thread: Option<&'a str>,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    /// Sets the bot's reaction on a message, or clears it (Python's `set_reaction`).
    fn set_reaction<'a>(
        &'a self,
        _conversation: &'a str,
        _platform_message_id: &'a str,
        _reaction: Option<&'a str>,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    /// Rewrites an existing stored message in place when the adapter supports it.
    fn edit_stored<'a>(&'a self, _edit: StoredEdit<'a>) -> BoxFut<'a, Result<(), EditError>> {
        Box::pin(async {
            Err(EditError::NotApplied(
                "stored message edits are unsupported".into(),
            ))
        })
    }

    /// Sends `bytes`, the admitted file described by `attachment`, with a message; the
    /// platform's message id when it returns one. No path reaches the adapter, so nothing
    /// reopens the source.
    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>>;

    /// Downloads an inbound message's file into `into` and says what it stored.
    ///
    /// `max_bytes` is the largest file the caller accepts. The caller supplies it (the
    /// attachment manager's per-platform limit); no adapter carries a size limit of its own.
    /// A larger file fails with [`AdapterError::Platform`] and leaves nothing at `into`.
    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment>;
}
