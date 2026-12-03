//! The Python leg's welcome and bidirectional relay.

use std::future::pending;
use std::sync::Arc;

use futures_util::future::FusedFuture;
use futures_util::{StreamExt, stream};
use gobby_core::family::websocket::WsFrame;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::websocket::broker::{Batch, MAX_QUEUED_BATCHES, MAX_QUEUED_BYTES};
use crate::websocket::connection::Connection;
use crate::websocket::dispatch::{Claims, Verified};
use crate::websocket::registry::WsRegistry;
use crate::websocket::subscriptions::{EntryMode, is_subscription_control};
use crate::websocket::transport_support::{close_frame, close_leg, send_leg};

use super::leg_free::json_text;
use super::{BRIDGE_GONE, KEEPALIVE, Keepalive, NativeWs, Relay, SHUTDOWN, TOO_BIG, pong_due};

impl NativeWs {
    pub(super) async fn serve_verified(
        self,
        mut relay: Relay,
        registry: Arc<WsRegistry>,
        connection: Connection,
    ) {
        let context = Arc::clone(connection.context());
        // The relay's own exits end the connection, so no writer signal preempts it.
        connection
            .run_with(
                &mut relay,
                pending::<()>(),
                move |relay, scheduler, greeting| {
                    Box::pin(async move {
                        let Some((welcome, early_frames)) = self.welcome(relay).await else {
                            return;
                        };
                        if !greeting.send(welcome).await {
                            // The writer is gone; a generation stop that landed meanwhile wins.
                            let frame = self.writer_stop_frame(&mut relay.stop);
                            close_leg(&mut relay.leg_tx, frame).await;
                            return;
                        }
                        let claims = Claims {
                            registry: Some(registry),
                            verified: Some(Verified {
                                scheduler,
                                connection: context,
                            }),
                        };
                        self.pump(relay, claims, early_frames).await;
                    })
                },
                |relay| {
                    Box::pin(async move {
                        let frame = relay
                            .stop
                            .try_recv()
                            .unwrap_or_else(|_| close_frame(CloseCode::Away, SHUTDOWN));
                        close_leg(&mut relay.leg_tx, frame).await;
                        if !relay.done.is_terminated() {
                            let _ = (&mut relay.done).await;
                        }
                    })
                },
            )
            .await;
    }

    pub(super) async fn serve_raw(
        &self,
        relay: &mut Relay,
        entry: EntryMode,
        registry: Option<Arc<WsRegistry>>,
    ) {
        let early_frames = if entry == EntryMode::Browser {
            let Some((welcome, early_frames)) = self.welcome(relay).await else {
                return;
            };
            if self
                .inner
                .broker
                .greet(&relay.registration, welcome)
                .await
                .is_err()
            {
                let frame = self.writer_stop_frame(&mut relay.stop);
                close_leg(&mut relay.leg_tx, frame).await;
                return;
            }
            early_frames
        } else {
            Vec::new()
        };
        let claims = Claims {
            registry,
            verified: None,
        };
        self.pump(relay, claims, early_frames).await;
    }

    fn writer_stop_frame(&self, stop: &mut oneshot::Receiver<CloseFrame>) -> CloseFrame {
        // Retirement holds this lock until it has published the reason to the relay.
        let state = self.lock_state();
        stop.try_recv().unwrap_or_else(|_| {
            if state.shutting_down {
                close_frame(CloseCode::Away, SHUTDOWN)
            } else {
                close_frame(CloseCode::Error, "")
            }
        })
    }

    /// Reads the leg's first application frame. Any earlier end of either side is
    /// handled as the relay handles it and yields none.
    async fn welcome(&self, relay: &mut Relay) -> Option<(WsFrame, Vec<Message>)> {
        let broker = &self.inner.broker;
        let mut early_frames = Vec::new();
        let mut early_bytes = 0usize;
        loop {
            tokio::select! {
                message = relay.public.next() => {
                    let close = match message {
                        Some(Ok(frame @ (Message::Text(_) | Message::Binary(_)))) => {
                            early_bytes = early_bytes.saturating_add(frame.len());
                            if early_frames.len() < MAX_QUEUED_BATCHES && early_bytes <= MAX_QUEUED_BYTES {
                                early_frames.push(frame);
                                continue;
                            }
                            broker.retire_overflow(&relay.registration)
                        }
                        Some(Ok(Message::Close(frame))) => {
                            broker.disconnect(&relay.registration);
                            frame.unwrap_or_else(|| close_frame(CloseCode::Error, ""))
                        }
                        Some(Err(WsError::Capacity(_))) => {
                            broker.retire_with(&relay.registration, CloseCode::Size, TOO_BIG);
                            close_frame(CloseCode::Size, TOO_BIG)
                        }
                        Some(Ok(_)) => continue,
                        Some(Err(_)) | None => {
                            broker.disconnect(&relay.registration);
                            close_frame(CloseCode::Error, "")
                        }
                    };
                    close_leg(&mut relay.leg_tx, close).await;
                    return None;
                }
                message = relay.leg_rx.next() => match message {
                    Some(Ok(Message::Text(text))) => return Some((WsFrame::Text(text.as_str().to_owned()), early_frames)),
                    Some(Ok(Message::Binary(bytes))) => return Some((WsFrame::Binary(bytes.to_vec()), early_frames)),
                    Some(Ok(Message::Close(frame))) => {
                        let frame = frame.unwrap_or_else(|| close_frame(CloseCode::Error, ""));
                        broker.close(&relay.registration, frame);
                        return None;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        broker.close(&relay.registration, close_frame(CloseCode::Error, BRIDGE_GONE));
                        return None;
                    }
                },
                frame = &mut relay.stop => {
                    let frame = frame.unwrap_or_else(|_| close_frame(CloseCode::Error, ""));
                    close_leg(&mut relay.leg_tx, frame).await;
                    return None;
                }
                _ = &mut relay.done => {
                    let frame = self.writer_stop_frame(&mut relay.stop);
                    close_leg(&mut relay.leg_tx, frame).await;
                    return None;
                }
            }
        }
    }

    /// Relays frames between the public and private sides, taking each frame a Native
    /// family registered. Every exit path either closes or retires the registration
    /// itself. None of them calls `disconnect` after an ordered close, which would drop
    /// the queued close frame ahead of the broker's retirement.
    async fn pump(&self, relay: &mut Relay, mut claims: Claims<'_>, early_frames: Vec<Message>) {
        let Relay {
            registration,
            public,
            leg_tx,
            leg_rx,
            settings,
            stop,
            done,
        } = relay;
        let mut public = stream::iter(early_frames.into_iter().map(Ok)).chain(public);
        let broker = &self.inner.broker;
        let mut keepalive = Keepalive::new(*settings);
        loop {
            tokio::select! {
                message = public.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(app) = broker.receive(registration, text.as_str())
                            && !claims.take(broker, registration, app.as_bytes()).await
                            && !send_leg(leg_tx, Message::text(app.to_owned())).await
                        {
                            let frame = close_frame(CloseCode::Error, BRIDGE_GONE);
                            broker.close(registration, frame);
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        let claimed = match json_text(&bytes) {
                            Some(text) if is_subscription_control(&text) => {
                                broker.receive(registration, &text).is_none()
                            }
                            Some(text) => claims.take(broker, registration, text.as_bytes()).await,
                            None => false,
                        };
                        if !claimed && !send_leg(leg_tx, Message::Binary(bytes)).await {
                            broker.close(registration, close_frame(CloseCode::Error, BRIDGE_GONE));
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => keepalive.pong(),
                    Some(Ok(Message::Close(frame))) => {
                        broker.disconnect(registration);
                        let frame = frame.unwrap_or_else(|| close_frame(CloseCode::Error, ""));
                        close_leg(leg_tx, frame).await;
                        break;
                    }
                    Some(Err(WsError::Capacity(_))) => {
                        broker.retire_with(registration, CloseCode::Size, TOO_BIG);
                        close_leg(leg_tx, close_frame(CloseCode::Size, TOO_BIG)).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        broker.disconnect(registration);
                        close_leg(leg_tx, close_frame(CloseCode::Error, "")).await;
                        break;
                    }
                },
                message = leg_rx.next() => match message {
                    Some(Ok(Message::Text(text))) => match Batch::text(text) {
                        Ok(batch) => broker.relay_reply(registration, batch),
                        Err(_) => {
                            broker.retire_with(registration, CloseCode::Size, TOO_BIG);
                            close_leg(leg_tx, close_frame(CloseCode::Size, TOO_BIG)).await;
                            break;
                        }
                    },
                    Some(Ok(Message::Binary(bytes))) => match Batch::binary(bytes) {
                        Ok(batch) => broker.relay_reply(registration, batch),
                        Err(_) => {
                            broker.retire_with(registration, CloseCode::Size, TOO_BIG);
                            close_leg(leg_tx, close_frame(CloseCode::Size, TOO_BIG)).await;
                            break;
                        }
                    },
                    Some(Ok(Message::Close(frame))) => {
                        let frame = frame.unwrap_or_else(|| close_frame(CloseCode::Error, ""));
                        broker.close(registration, frame);
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        broker.close(registration, close_frame(CloseCode::Error, BRIDGE_GONE));
                        break;
                    }
                },
                frame = &mut *stop => {
                    let frame = frame.unwrap_or_else(|_| close_frame(CloseCode::Error, ""));
                    close_leg(leg_tx, frame).await;
                    break;
                }
                _ = &mut *done => {
                    let frame = self.writer_stop_frame(stop);
                    close_leg(leg_tx, frame).await;
                    break;
                }
                _ = keepalive.tick.tick() => keepalive.ping(broker, registration),
                _ = pong_due(keepalive.deadline) => {
                    broker.retire_with(registration, CloseCode::Error, KEEPALIVE);
                    close_leg(leg_tx, close_frame(CloseCode::Error, KEEPALIVE)).await;
                    break;
                }
            }
        }
    }
}
