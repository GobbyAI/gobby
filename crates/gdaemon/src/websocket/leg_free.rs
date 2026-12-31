//! The worker-independent public WebSocket: Python's entry decision, then a driver that
//! never dials a leg.

use std::borrow::Cow;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, Response};
use futures_util::StreamExt;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsFrame;
use gobby_core::json::quote;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{Role, frame::coding::CloseCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use uuid::Uuid;

use crate::websocket::admission::{self, AUTHENTICATION_REQUIRED, Refused};
use crate::websocket::broker::{Batch, BroadcastBroker, Registration};
use crate::websocket::connection::Connection;
use crate::websocket::dispatch::{BROWSER_REFUSED, Claims, Verified, permitted};
use crate::websocket::lifetime::{AUTHENTICATION_CLOSE, Credential, Lifetime};
use crate::websocket::registry::WsRegistry;
use crate::websocket::subscriptions::{EntryMode, INVALID_JSON};
use crate::websocket::transport_support::{close_after_upgrade, close_frame, handshake};

use super::{KEEPALIVE, Keepalive, NativeWs, Settings, TOO_BIG, pong_due, public_config};

/// Python's ping reply on a socket whose latency is unmeasured.
const PONG: &str = r#"{"type": "pong", "latency": 0.0}"#;

/// Answers an upgrade the entry refused: HTTP on the direct entry, a close on the browser's.
pub(super) fn refuse(
    refused: Refused,
    response: Response<Body>,
    upgrade: OnUpgrade,
) -> Response<Body> {
    match refused {
        Refused::Http(status, body) => admission::raw_response(status, body),
        Refused::Close => {
            let code = CloseCode::from(AUTHENTICATION_CLOSE);
            close_after_upgrade(upgrade, close_frame(code, AUTHENTICATION_REQUIRED));
            response
        }
    }
}

impl NativeWs {
    /// Admits one public upgrade with no Python leg. A handshake refusal is answered
    /// first. Without settings the server is disabled and keeps the legacy unavailable
    /// answers; otherwise Python's owner decides the upgrade.
    pub(super) fn accept_leg_free(
        &self,
        mut request: Request<Body>,
        entry: EntryMode,
        settings: Option<Settings>,
        credential: Result<Option<Credential>, Refused>,
    ) -> Response<Body> {
        let response = match handshake(&request) {
            Ok(response) => response,
            Err(refusal) => return *refusal,
        };
        let upgrade = hyper::upgrade::on(&mut request);
        let Some(settings) = settings else {
            return self.unavailable_for(entry, response, upgrade);
        };
        let decided = admission::decide(entry, &request)
            .and_then(|caller| credential.map(|credential| (caller, credential)));
        let (caller, credential) = match decided {
            Ok(decided) => decided,
            Err(refused) => return refuse(refused, response, upgrade),
        };
        // The front door attaches the selected claims to every upgrade it routes here, so a
        // request without them did not come through it.
        let Some(registry) = request.extensions().get::<Arc<WsRegistry>>().cloned() else {
            return self.unavailable_for(entry, response, upgrade);
        };
        let transport = self.clone();
        let lifetime = self.lifetime(credential);
        tokio::spawn(async move {
            let Ok(upgraded) = upgrade.await else {
                return;
            };
            let io = TokioIo::new(upgraded);
            transport
                .serve_leg_free(io, settings, registry, caller, entry, lifetime)
                .await;
        });
        response
    }

    pub(in crate::websocket) async fn serve_leg_free<S>(
        &self,
        io: S,
        settings: Settings,
        registry: Arc<WsRegistry>,
        caller: Caller,
        entry: EntryMode,
        lifetime: Option<Lifetime>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let socket =
            WebSocketStream::from_raw_socket(io, Role::Server, Some(public_config(settings))).await;
        let (sink, stream) = socket.split();
        let (writer_finished, writer_done) = oneshot::channel();
        let broker = &self.inner.broker;
        let confined = matches!(caller, Caller::BrowserConfined(_));
        let (registration, connection) = {
            let state = self.lock_state();
            if state.shutting_down {
                return;
            }
            let Ok(registration) = broker.register_greeting(
                self.next_connection_id(),
                entry,
                confined,
                sink,
                move || {
                    let _ = writer_finished.send(());
                },
            ) else {
                return;
            };
            let Some(connection) = Connection::new(
                Arc::clone(&self.inner.connections),
                broker.clone(),
                registration.clone(),
                caller,
                registry.lifecycle().to_vec(),
                settings.max_message_size.get(),
            ) else {
                return;
            };
            (registration, connection)
        };
        let broker = broker.clone();
        let context = Arc::clone(connection.context());
        let welcome = welcome_frame(entry, &context.caller, &registry, confined);
        connection
            .with_lifetime(lifetime)
            .run(welcome, writer_done, move |scheduler| {
                let claims = Claims {
                    registry: Some(registry),
                    verified: Some(Verified {
                        scheduler,
                        connection: context,
                    }),
                };
                Box::pin(pump(stream, broker, registration, settings, claims))
            })
            .await;
    }
}

fn welcome_frame(
    entry: EntryMode,
    caller: &Caller,
    registry: &WsRegistry,
    confined: bool,
) -> WsFrame {
    let client_id = Uuid::new_v4().to_string();
    let user_id = match (entry, caller) {
        (EntryMode::Direct, Caller::ApiKey { user_id, .. }) => user_id.clone(),
        // Python draws the adapter's ID independently of the client ID.
        _ => format!("local-web-{}", &Uuid::new_v4().simple().to_string()[..8]),
    };
    let conversations = if confined {
        Vec::new()
    } else {
        registry.conversation_ids()
    };
    let conversations = conversations
        .iter()
        .map(|id| quote(id, true))
        .collect::<Vec<_>>()
        .join(", ");
    WsFrame::Text(format!(
        r#"{{"type": "connection_established", "client_id": "{client_id}", "user_id": {}, "latency": 0.0, "conversation_ids": [{conversations}]}}"#,
        quote(&user_id, true),
    ))
}

async fn pump(
    mut stream: impl futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
    broker: BroadcastBroker,
    registration: Registration,
    settings: Settings,
    mut claims: Claims<'_>,
) {
    let mut keepalive = Keepalive::new(settings);
    loop {
        let frame = tokio::select! {
            frame = stream.next() => frame,
            _ = keepalive.tick.tick() => {
                keepalive.ping(&broker, &registration);
                continue;
            }
            _ = pong_due(keepalive.deadline) => {
                broker.retire_with(&registration, CloseCode::Error, KEEPALIVE);
                return;
            }
        };
        match frame {
            Some(Ok(Message::Text(text))) => {
                application(&broker, &registration, &mut claims, text.as_str()).await
            }
            Some(Ok(Message::Binary(bytes))) => match json_text(&bytes) {
                Some(text) => application(&broker, &registration, &mut claims, &text).await,
                // Undecodable bytes are invalid input like any other (ruling 48ef863c).
                None => broker.reply_static(&registration, INVALID_JSON),
            },
            Some(Ok(Message::Pong(_))) => keepalive.pong(),
            Some(Ok(Message::Close(_))) | None => return,
            Some(Err(WsError::Capacity(_))) => {
                broker.retire_with(&registration, CloseCode::Size, TOO_BIG);
                return;
            }
            Some(Err(_)) => return,
            Some(Ok(_)) => {}
        }
    }
}

/// One application frame in Python's order (`server.py:490-590`). The broker answers
/// invalid JSON, a non-object, a non-string type and the subscription controls. A claimed
/// type runs in its scheduled slot. A confined caller is then held to the browser
/// allow-list and selectors, ping is answered, and any other type is unknown.
async fn application(
    broker: &BroadcastBroker,
    registration: &Registration,
    claims: &mut Claims<'_>,
    text: &str,
) {
    let Some(payload) = broker.receive(registration, text) else {
        return;
    };
    if claims.take(broker, registration, payload.as_bytes()).await {
        return;
    }
    // The broker passes on only a JSON object whose type is a string.
    let Ok(frame) = serde_json::from_str::<Value>(payload) else {
        return;
    };
    let Some(kind) = frame.get("type").and_then(Value::as_str) else {
        return;
    };
    let permitted = claims
        .verified
        .as_ref()
        .is_some_and(|verified| permitted(&verified.connection.caller, kind, &frame));
    if !permitted {
        broker.reply_static(registration, BROWSER_REFUSED);
    } else if kind == "ping" {
        broker.reply_static(registration, PONG);
    } else {
        let message = quote(&format!("Unknown message type: {kind}"), true);
        let reply = format!(r#"{{"type": "error", "code": "ERROR", "message": {message}}}"#);
        match Batch::text(reply.into()) {
            Ok(batch) => broker.reply(registration, batch),
            // A reply beyond the connection's whole queue bound cannot be held.
            Err(_) => broker.retire_with(registration, CloseCode::Size, TOO_BIG),
        }
    }
}

/// The text `json.loads` reads from a binary frame: the encoding `json.detect_encoding`
/// names, with its byte order mark removed. `None` when the bytes do not decode.
pub(super) fn json_text(bytes: &[u8]) -> Option<Cow<'_, str>> {
    match bytes {
        [0, 0, 0xFE, 0xFF, rest @ ..] => utf32(rest, u32::from_be_bytes),
        [0xFF, 0xFE, 0, 0, rest @ ..] => utf32(rest, u32::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => std::str::from_utf8(rest).ok().map(Cow::Borrowed),
        [0, 0, _, _, ..] => utf32(bytes, u32::from_be_bytes),
        [0, _, _, _, ..] | [0, _] => utf16(bytes, u16::from_be_bytes),
        [_, 0, 0, 0, ..] => utf32(bytes, u32::from_le_bytes),
        [_, 0, _, _, ..] | [_, 0] => utf16(bytes, u16::from_le_bytes),
        _ => std::str::from_utf8(bytes).ok().map(Cow::Borrowed),
    }
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Option<Cow<'_, str>> {
    let (units, []) = bytes.as_chunks::<2>() else {
        return None;
    };
    char::decode_utf16(units.iter().map(|pair| unit(*pair)))
        .collect::<Result<String, _>>()
        .ok()
        .map(Cow::Owned)
}

fn utf32(bytes: &[u8], unit: fn([u8; 4]) -> u32) -> Option<Cow<'_, str>> {
    let (units, []) = bytes.as_chunks::<4>() else {
        return None;
    };
    units
        .iter()
        .map(|quad| char::from_u32(unit(*quad)))
        .collect::<Option<String>>()
        .map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::json_text;

    const FRAME: &str = r#"{"type":"a"}"#;

    fn utf16(text: &str, big: bool, bom: bool) -> Vec<u8> {
        let units = bom.then_some(0xFEFF).into_iter().chain(text.encode_utf16());
        units
            .flat_map(|unit| {
                if big {
                    unit.to_be_bytes()
                } else {
                    unit.to_le_bytes()
                }
            })
            .collect()
    }

    fn utf32(text: &str, big: bool, bom: bool) -> Vec<u8> {
        let points = bom
            .then_some(0xFEFF)
            .into_iter()
            .chain(text.chars().map(u32::from));
        points
            .flat_map(|point| {
                if big {
                    point.to_be_bytes()
                } else {
                    point.to_le_bytes()
                }
            })
            .collect()
    }

    /// Each case is what `bytes.decode(json.detect_encoding(bytes), "surrogatepass")`
    /// returns under CPython 3.13, or `None` where it raises.
    #[test]
    fn binary_frames_decode_as_json_loads_does() {
        let cases: Vec<(Vec<u8>, Option<&str>)> = vec![
            (FRAME.as_bytes().to_vec(), Some(FRAME)),
            (
                [b"\xEF\xBB\xBF".as_slice(), FRAME.as_bytes()].concat(),
                Some(FRAME),
            ),
            (utf16(FRAME, false, true), Some(FRAME)),
            (utf16(FRAME, true, true), Some(FRAME)),
            (utf16(FRAME, false, false), Some(FRAME)),
            (utf16(FRAME, true, false), Some(FRAME)),
            (utf16(r#"{"t":"é"}"#, false, false), Some(r#"{"t":"é"}"#)),
            (utf32(FRAME, false, true), Some(FRAME)),
            (utf32(FRAME, true, true), Some(FRAME)),
            (utf32(FRAME, false, false), Some(FRAME)),
            (utf32(FRAME, true, false), Some(FRAME)),
            (b"{\x00\"".to_vec(), Some("{\0\"")),
            (b"1\x00".to_vec(), Some("1")),
            (b"\x001".to_vec(), Some("1")),
            (Vec::new(), Some("")),
            (b"\xFF".to_vec(), None),
            (b"\xFF\xFE{".to_vec(), None),
        ];
        for (bytes, expected) in cases {
            assert_eq!(json_text(&bytes).as_deref(), expected, "{bytes:02x?}");
        }
    }
}
