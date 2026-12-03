//! The worker-independent driver for a pre-admitted public WebSocket.

use std::sync::Arc;

use futures_util::StreamExt;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsFrame;
use gobby_core::json::quote;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{Role, frame::coding::CloseCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use uuid::Uuid;

use crate::websocket::broker::{BroadcastBroker, Registration};
use crate::websocket::connection::Connection;
use crate::websocket::dispatch::{Claims, Verified};
use crate::websocket::registry::WsRegistry;
use crate::websocket::subscriptions::EntryMode;

use super::{KEEPALIVE, Keepalive, NativeWs, Settings, TOO_BIG, pong_due, public_config};

impl NativeWs {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "public leg-free admission is wired separately")
    )]
    pub(in crate::websocket) async fn serve_leg_free<S>(
        &self,
        io: S,
        settings: Settings,
        registry: Arc<WsRegistry>,
        caller: Caller,
        entry: EntryMode,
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
            let Ok(registration) = broker.register(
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
            ) else {
                return;
            };
            (registration, connection)
        };
        let broker = broker.clone();
        let context = Arc::clone(connection.context());
        let welcome = welcome_frame(entry, &context.caller, &registry, confined);
        connection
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
        _ => format!("local-web-{}", &client_id[..8]),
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
            Some(Ok(Message::Binary(bytes))) => {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    application(&broker, &registration, &mut claims, text).await;
                }
            }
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
    if let Ok(frame) = serde_json::from_str::<serde_json::Value>(payload)
        && frame.get("type").and_then(serde_json::Value::as_str) == Some("ping")
    {
        broker.reply_static(registration, r#"{"type": "pong", "latency": 0.0}"#);
    }
}
