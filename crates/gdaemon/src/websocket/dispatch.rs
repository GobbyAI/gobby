//! Native handling of a Native family's registered message types on an admitted socket.
//!
//! A registered claim runs only for a caller the front door verified, and only when that
//! caller's confinement agrees with the confinement Python reported for the same socket.
//! A confined caller is then held to Python's browser allow-list and selectors before its
//! handler runs. Every other frame, and every frame no family registered, keeps the
//! Python path unchanged.

use std::sync::Arc;

use axum::http::Request;
use axum::http::header::AUTHORIZATION;
use gobby_core::admission::{Admission, Caller, selectors_match};
use gobby_core::family::websocket::{WsConnection, WsFrame};
use serde_json::Value;

use super::broker::{BroadcastBroker, Registration};
use super::registry::{ClaimMatch, WsRegistry};
use super::scheduler::Scheduler;
use super::subscriptions::EntryMode;
use crate::front_door::auth::ResolvedKey;

/// Python's confinement refusal, byte for byte: the error envelope of
/// `handlers/core.py:36-61` under default `json.dumps` separators.
pub(super) const BROWSER_REFUSED: &str =
    r#"{"type": "error", "code": "ERROR", "message": "Browser message refused"}"#;

/// Python's envelope for a handler that failed, carrying no detail of the failure.
pub(super) const INTERNAL_ERROR: &str =
    r#"{"type": "error", "code": "ERROR", "message": "Internal server error"}"#;

/// The message types a confined browser may send: Python's `BROWSER_WS_MESSAGES`
/// (`src/gobby/servers/browser_sessions.py:111-124`).
const BROWSER_WS_MESSAGES: [&str; 10] = [
    "ping",
    "heartbeat",
    "terminal_list",
    "terminal_attach",
    "terminal_detach",
    "terminal_focus",
    "terminal_set_viewport",
    "terminal_set_scroll_offset",
    "workspace_attach",
    "workspace_snapshot",
];

/// Types the bridged socket always leaves to the broker or to Python.
const RESERVED: [&str; 3] = ["subscribe", "unsubscribe", "ping"];

/// The caller the front door verified for an upgrade. The direct entry is Python's API-key
/// endpoint, so it follows the key that authentication resolved from an exact `Bearer `
/// value. The browser entry follows the admission, which never yields a caller class the
/// public WebSocket cannot carry.
pub(super) fn verified_caller<B>(entry: EntryMode, request: &Request<B>) -> Option<Caller> {
    match entry {
        EntryMode::Direct => {
            let bearer = request
                .headers()
                .get(AUTHORIZATION)
                .is_some_and(|value| value.as_bytes().starts_with(b"Bearer "));
            let ResolvedKey(key) = request.extensions().get::<ResolvedKey>()?;
            bearer.then(|| Caller::ApiKey {
                user_id: key.user_id.clone(),
                machine_id: key.machine_id.clone(),
                key_id: key.key_id.clone(),
            })
        }
        EntryMode::Browser => match request.extensions().get::<Admission>()? {
            Admission::Admitted(
                caller @ (Caller::ApiKey { .. }
                | Caller::Browser { .. }
                | Caller::BrowserConfined(_)
                | Caller::Agent(_)),
            ) => Some(caller.clone()),
            _ => None,
        },
    }
}

/// The verified caller when its confinement matches the confinement Python reported for
/// the socket. A missing or disputed identity yields none, so the socket gets no native
/// handling.
pub(super) fn agreed(caller: Option<Caller>, python_confined: bool) -> Option<Caller> {
    caller.filter(|caller| matches!(caller, Caller::BrowserConfined(_)) == python_confined)
}

/// The socket's verified context, for a caller whose identity the transport agreed.
pub(super) struct Verified<'a> {
    pub(super) scheduler: &'a mut Scheduler,
    pub(super) connection: Arc<WsConnection>,
}

/// Native claim handling for one socket. With no registry every frame is Python's.
#[derive(Default)]
pub(super) struct Claims<'a> {
    pub(super) registry: Option<Arc<WsRegistry>>,
    pub(super) verified: Option<Verified<'a>>,
}

impl Claims<'_> {
    /// Takes one application frame when a Native family registered its type, so it never
    /// reaches the leg. Returns false for a frame Python keeps.
    pub(super) async fn take(
        &mut self,
        broker: &BroadcastBroker,
        registration: &Registration,
        payload: &[u8],
    ) -> bool {
        let Some(registry) = self.registry.as_deref() else {
            return false;
        };
        let Ok(frame) = serde_json::from_slice::<Value>(payload) else {
            return false;
        };
        let Some(kind) = frame.get("type").and_then(Value::as_str) else {
            return false;
        };
        if RESERVED.contains(&kind) {
            return false;
        }
        let claim = match registry.lookup(kind) {
            ClaimMatch::Unclaimed => return false,
            ClaimMatch::Conflict => None,
            ClaimMatch::Claimed(claim) => Some(claim),
        };
        let Some(verified) = self.verified.as_mut() else {
            broker.reply_static(registration, BROWSER_REFUSED);
            return true;
        };
        let connection = Arc::clone(&verified.connection);
        let permitted = permitted(&connection.caller, kind, &frame);
        let Some(claim) = claim else {
            // A conflicting registration has no handler and no schedule.
            let reply = if permitted {
                INTERNAL_ERROR
            } else {
                BROWSER_REFUSED
            };
            broker.reply_static(registration, reply);
            return true;
        };
        let schedule = (claim.claim.schedule)(&frame);
        let port = Arc::clone(&claim.port);
        let message_type = claim.claim.message_type;
        // A refusal takes the slot its handler would have taken, behind the same predecessors.
        let task = async move {
            let reply = if !permitted {
                BROWSER_REFUSED
            } else if port.handle(&connection, message_type, frame).await.is_err() {
                tracing::warn!(
                    connection = connection.id.get(),
                    message_type,
                    "WebSocket handler failed"
                );
                INTERNAL_ERROR
            } else {
                return;
            };
            let _ = connection
                .sender
                .send(WsFrame::Text(reply.to_owned()))
                .await;
        };
        verified.scheduler.dispatch(schedule, task).await;
        true
    }
}

/// Python's browser gate (`src/gobby/servers/websocket/server.py:500-509`): a confined
/// caller may send only allow-listed types whose selectors at every depth match its claim.
pub(super) fn permitted(caller: &Caller, kind: &str, frame: &Value) -> bool {
    match caller {
        Caller::BrowserConfined(confinement) => {
            BROWSER_WS_MESSAGES.contains(&kind)
                && selectors_match(
                    frame,
                    &confinement.project_id,
                    confinement.session_id.as_deref(),
                )
        }
        _ => true,
    }
}
