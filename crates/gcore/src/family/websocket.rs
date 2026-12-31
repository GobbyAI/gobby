//! Family-facing WebSocket callbacks. The daemon owns transport and dispatch.

use std::sync::Arc;

use serde_json::Value;

use crate::admission::Caller;
use crate::route_family::BoxFut;

/// An identifier issued by the daemon for a logical connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WsConnectionId(u64);

impl WsConnectionId {
    /// Wraps an identifier issued by the broker.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the numeric identifier used on the private bridge.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// An admitted connection shared by all callbacks and its owning families.
///
/// Families store connection metadata in their own maps keyed by this ID. A family reads another
/// family's metadata through that owner's public API. Register dependent Session cleanup before
/// the hook that removes the metadata it needs.
pub struct WsConnection {
    /// Stable across all callbacks for the connection.
    pub id: WsConnectionId,
    /// Caller verified at the public upgrade.
    pub caller: Caller,
    /// A connection-targeted sender that can outlive the current callback.
    pub sender: Arc<dyn WsSender>,
}

/// How a claim is scheduled. Chain keys share one namespace per connection.
pub enum WsSchedule {
    /// Completes before the next frame is read.
    OnLoop,
    /// Queued behind earlier work on this key and cancelled on disconnect.
    OffLoop { chain_key: String },
    /// Queued behind earlier work on this key and allowed to finish after disconnect.
    Durable { chain_key: String },
}

/// An exact type claim and its pure, total classifier for untrusted JSON inputs.
pub struct WsClaim {
    /// Exact value of the message's type field.
    pub message_type: &'static str,
    /// Computes the schedule without invoking the handler.
    pub schedule: fn(&Value) -> WsSchedule,
}

/// A WebSocket application frame.
pub enum WsFrame {
    /// UTF-8 text.
    Text(String),
    /// Binary bytes.
    Binary(Vec<u8>),
}

/// The writer could not send the frame to the selected connection.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WsSendRefused;

/// A handler failed. The transport supplies the public error envelope.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WsHandlerError;

/// An unfiltered sender bound to one registration, safe to retain after the callback returns.
pub trait WsSender: Send + Sync + 'static {
    /// The transport's application message ceiling for this socket.
    fn inbound_message_limit(&self) -> Option<usize> {
        None
    }

    /// Subscribes the current socket to workspace events. Senders without a live
    /// workspace-capable registration refuse the request.
    fn subscribe_workspace(
        &self,
        _workspace_id: &str,
        _project_id: Option<&str>,
    ) -> Result<(), WsSendRefused> {
        Err(WsSendRefused)
    }

    /// Enqueues the frame during this call. The receipt completes after the socket write.
    ///
    /// Dropping the receipt leaves the queued send in place. A failed write, retired connection,
    /// or cleared queue completes the receipt with refusal.
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>>;

    /// Requests close during this call and returns a receipt for the socket's close write.
    ///
    /// This also covers the close written during retirement if the queue was full.
    /// A close on a retired registration is refused.
    fn close(&self, code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>>;
}

/// A native family's declared message types and handlers.
pub trait WsClaimPort: Send + Sync {
    /// The exact message types this family owns.
    fn claims(&self) -> &'static [WsClaim];

    /// Handles a permitted frame with the verified connection identity.
    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>>;
}

/// Attachment hooks run before Session hooks. Within a phase, hooks run in registration order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WsDisconnectPhase {
    /// Release connection-owned attachments.
    Attachment,
    /// Clean up attached session state before its owner's hook removes the metadata.
    Session,
}

/// The daemon decides the reason from its shutdown state, independent of who closed the socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WsDisconnectReason {
    /// The socket disconnected after daemon shutdown began, including when the peer closed first.
    DaemonShutdown,
    /// The socket disconnected during normal operation.
    SocketClose,
}

/// Callbacks for a native family's connected clients.
///
/// Daemon shutdown marks shutdown active and deactivates family services before requesting
/// 1001 closes and running shutdown disconnect hooks. Family-wide deactivation and
/// per-connection cleanup must compose.
pub trait WsLifecyclePort: Send + Sync {
    /// Runs after the welcome frame reaches the socket.
    fn connected<'a>(
        &'a self,
        _connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Ok(()) })
    }

    /// Selects the phase to run after connection-owned cancellable work has stopped.
    fn disconnect_phase(&self) -> WsDisconnectPhase {
        WsDisconnectPhase::Session
    }

    /// Runs once when the connection closes, including on a failed welcome write.
    fn disconnected<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Supplies the ordered active conversation IDs for unrestricted welcome frames.
pub trait WsConversationIds: Send + Sync {
    /// Returns the active conversation IDs.
    fn conversation_ids(&self) -> Vec<String>;
}

/// The immutable WebSocket ports selected from a Native family.
#[derive(Default)]
pub struct WsFamilyPorts {
    /// Registered message types.
    pub claims: Option<Arc<dyn WsClaimPort>>,
    /// Registered connection callbacks.
    pub lifecycle: Option<Arc<dyn WsLifecyclePort>>,
    /// Optional active conversation source.
    pub conversation_ids: Option<Arc<dyn WsConversationIds>>,
}
