//! Attach mode: JSON-RPC to a running Codex daemon over the WebSocket that
//! `codex app-server --listen unix://PATH` serves, one message per text frame. The
//! configured socket is trusted as the user's own daemon; its peer is not checked.

use std::io;

use serde_json::Value;
#[cfg(unix)]
use serde_json::json;

use super::super::ClientError;
use super::super::transport::Writer;
use super::CodexLaunchOptions;

#[cfg(unix)]
pub(super) use socket::connect;

/// The write side of the frame seam: one JSON-RPC message per stdin line or per
/// WebSocket text frame.
pub(super) enum Outbound {
    Lines(Writer),
    #[cfg(unix)]
    Socket(socket::Sink),
}

impl Outbound {
    pub(super) async fn write_message(&self, message: &Value) -> io::Result<()> {
        match self {
            Self::Lines(writer) => writer.write_message(message).await,
            #[cfg(unix)]
            Self::Socket(sink) => sink.write_message(message).await,
        }
    }

    /// A JSON-RPC result; a closed connection is logged, never an error.
    pub(super) async fn result(&self, id: &Value, result: &Value) {
        match self {
            Self::Lines(writer) => writer.result(id, result).await,
            #[cfg(unix)]
            Self::Socket(sink) => {
                let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
                sink.reply(&response).await;
            }
        }
    }

    /// A JSON-RPC error; a closed connection is logged, never an error.
    pub(super) async fn error(&self, id: &Value, code: i64, message: &str) {
        match self {
            Self::Lines(writer) => writer.error(id, code, message).await,
            #[cfg(unix)]
            Self::Socket(sink) => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": code, "message": message},
                });
                sink.reply(&response).await;
            }
        }
    }

    /// The connection is lost: no later write starts a frame. A no-op for stdio,
    /// whose child is reaped by the teardown.
    pub(super) fn retire(&self) {
        #[cfg(unix)]
        if let Self::Socket(sink) = self {
            sink.retire();
        }
    }

    /// End the connection: EOF on the child's stdin, or a WebSocket Close to the
    /// daemon, which keeps serving its other clients.
    pub(super) async fn close(&self) {
        match self {
            Self::Lines(writer) => writer.close().await,
            #[cfg(unix)]
            Self::Socket(sink) => sink.close().await,
        }
    }
}

/// Launch settings that act on a spawned child, which attaching has none of. Any
/// that is set is refused before the socket is touched.
pub(super) fn refuse_unreachable(options: &CodexLaunchOptions) -> Result<(), ClientError> {
    let set: Vec<&str> = [
        ("command", !options.command.as_os_str().is_empty()),
        ("global_args", !options.global_args.is_empty()),
        ("config_overrides", !options.config_overrides.is_empty()),
        ("enabled_features", !options.enabled_features.is_empty()),
        ("disabled_features", !options.disabled_features.is_empty()),
        ("env_overrides", !options.env_overrides.is_empty()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(ClientError::Refused(format!(
        "{} cannot reach a running Codex daemon; leave it unset with daemon_socket",
        set.join(", ")
    )))
}

#[cfg(not(unix))]
pub(super) async fn connect(
    _socket: &std::path::Path,
    options: CodexLaunchOptions,
    _callbacks: super::CodexCallbacks,
) -> Result<super::CodexClient, ClientError> {
    refuse_unreachable(&options)?;
    Err(ClientError::Unsupported(
        "daemon_socket needs a unix socket".into(),
    ))
}

#[cfg(unix)]
mod socket {
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::stream::{SplitSink, SplitStream};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::Value;
    use tokio::net::UnixStream;
    use tokio::sync::{Mutex, Notify, mpsc};
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;

    use super::super::super::ClientError;
    use super::super::super::diagnostics::{credential_values, redact};
    use super::super::rpc::{Delivery, Reading, Shared};
    use super::super::{CodexCallbacks, CodexClient, CodexClock, CodexLaunchOptions, wait_for};
    use super::{Outbound, refuse_unreachable};

    type Connection = WebSocketStream<UnixStream>;

    /// Serialized writes to the daemon; empty once closed or given up.
    pub(in super::super) struct Sink {
        sink: Mutex<Option<SplitSink<Connection, Message>>>,
        /// Set once the connection is lost or closing. Whichever write holds the
        /// writer after that drops the sink, and none starts a frame.
        retired: AtomicBool,
        /// Tells the reader that a write was given up, so that it ends the connection.
        abandoned: Arc<Notify>,
    }

    impl Sink {
        pub(super) fn retire(&self) {
            self.retired.store(true, Ordering::SeqCst);
        }

        fn retired(&self) -> bool {
            self.retired.load(Ordering::SeqCst)
        }

        /// One frame, bounded like a request together with its wait for the writer. A
        /// daemon that stops reading loses the connection: the sink is dropped and the
        /// reader ends, and no write holds the writer past the bound. After the
        /// connection is retired, a write drops the sink and starts no frame.
        pub(super) async fn write_message(&self, message: &Value) -> io::Result<()> {
            let text = serde_json::to_string(message)?;
            let written = wait_for(CodexClock::Response, async {
                let mut guard = self.sink.lock().await;
                let result = match guard.as_mut() {
                    Some(_) if self.retired() => Err(lost()),
                    Some(sink) => sink
                        .send(Message::text(text))
                        .await
                        .map_err(io::Error::other),
                    None => Err(lost()),
                };
                if self.retired() {
                    drop(guard.take());
                }
                result
            });
            match written.await {
                Ok(result) => result,
                Err(_) => {
                    self.retire();
                    self.abandoned.notify_one();
                    if let Ok(mut sink) = self.sink.try_lock() {
                        drop(sink.take());
                    }
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the Codex daemon stopped taking frames",
                    ))
                }
            }
        }

        pub(super) async fn reply(&self, response: &Value) {
            if let Err(error) = self.write_message(response).await {
                log::debug!(
                    "Codex daemon connection closed while writing JSON-RPC response: {error}"
                );
            }
        }

        /// Send a Close and flush it. The wait for the writer and the flush share the
        /// forced-close bound. The reply is not awaited; the connection drops with the
        /// sink. A write that still holds the writer when the bound expires drops the
        /// sink when it ends.
        pub(super) async fn close(&self) {
            self.retire();
            let closing = async {
                match self.sink.lock().await.take() {
                    Some(mut sink) => sink.close().await,
                    None => Ok(()),
                }
            };
            match wait_for(CodexClock::ForcedClose, closing).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::debug!("Codex daemon connection failed while closing: {error}")
                }
                Err(_) => log::debug!("Codex daemon connection did not take the close frame"),
            }
        }
    }

    fn lost() -> io::Error {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the Codex daemon connection was lost",
        )
    }

    /// Attach to the daemon at `socket` and complete `initialize`. Every start
    /// failure names the socket, with the parent environment's credentials redacted.
    pub(in super::super) async fn connect(
        socket: &Path,
        options: CodexLaunchOptions,
        callbacks: CodexCallbacks,
    ) -> Result<CodexClient, ClientError> {
        refuse_unreachable(&options)?;
        let credentials = credential_values(&options.parent_env);
        let failure = |error: &str| {
            let message = format!(
                "Failed to attach to the Codex daemon at {}: {error}",
                socket.display()
            );
            ClientError::Launch(redact(&message, &credentials))
        };
        let (sink, frames) = open(socket).await.map_err(|error| failure(&error))?;
        let abandoned = Arc::new(Notify::new());
        let sink = Sink {
            sink: Mutex::new(Some(sink)),
            retired: AtomicBool::new(false),
            abandoned: abandoned.clone(),
        };
        let shared = Arc::new(Shared::new(
            Outbound::Socket(sink),
            callbacks,
            credentials.clone(),
        ));
        let reader = shared.clone();
        CodexClient::start(
            shared,
            move |deliveries| tokio::spawn(read(reader, frames, abandoned, deliveries)),
            None,
            options.experimental_api,
            |error, _stderr| failure(error),
        )
        .await
    }

    /// Connect and do the client handshake, bounded like a request.
    async fn open(
        socket: &Path,
    ) -> Result<(SplitSink<Connection, Message>, SplitStream<Connection>), String> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| error.to_string())?;
        let handshake = tokio_tungstenite::client_async("ws://localhost/", stream);
        let (connection, _response) = wait_for(CodexClock::Response, handshake)
            .await
            .map_err(|_| "the WebSocket handshake timed out".to_owned())?
            .map_err(|error| format!("WebSocket handshake failed: {error}"))?;
        Ok(connection.split())
    }

    /// The read side: each text frame is one message for the dispatcher; control
    /// frames are answered by the stream itself. A Close, a failed connection, the end
    /// of the stream or an abandoned write ends it. The connection is marked lost
    /// first, and closing the writer then sends the queued Close reply and drops the
    /// last half of the socket.
    async fn read(
        shared: Arc<Shared>,
        mut frames: SplitStream<Connection>,
        abandoned: Arc<Notify>,
        deliveries: mpsc::UnboundedSender<Delivery>,
    ) {
        let reading = Reading(shared);
        loop {
            let frame = tokio::select! {
                frame = frames.next() => frame,
                () = abandoned.notified() => break,
            };
            let Some(frame) = frame else {
                break;
            };
            match frame {
                Ok(Message::Text(text)) => reading.frame(text.as_bytes(), &deliveries),
                Ok(Message::Close(_)) => break,
                Ok(Message::Binary(bytes)) => {
                    log::warn!("Skipping binary Codex daemon frame ({} bytes)", bytes.len())
                }
                Ok(_) => {}
                Err(error) => {
                    log::warn!("Codex daemon connection failed: {error}");
                    break;
                }
            }
        }
        reading.0.lost();
        drop(frames);
        reading.0.writer.close().await;
    }
}
