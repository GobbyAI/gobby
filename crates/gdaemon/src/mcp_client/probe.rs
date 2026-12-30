//! The connect-time probe: `server/discover` first, then `initialize` for a server that does not
//! prove that it speaks the version without a handshake.
//!
//! rmcp's automatic mode falls back on fewer answers than Python's MCP client, and ends the
//! connect when an answer comes after the probe's limit. [`Probed`] closes both gaps: it turns
//! every answer that Python falls back on into a refusal that rmcp falls back on, and drops a
//! late one.

use std::borrow::Cow;
use std::time::Duration;

use rmcp::model::{
    ClientCapabilities, ClientConfig, ClientJsonRpcMessage, ClientRequest, ErrorCode, ErrorData,
    Implementation, ProtocolVersion, RequestId, ServerJsonRpcMessage, ServerResult,
};
use rmcp::service::RunningService;
use rmcp::transport::Transport;
use rmcp::{ClientLifecycleMode, RoleClient, serve_client_with_lifecycle};
use serde_json::Value;

/// How long a server gets to answer the probe, which is also rmcp's limit.
pub(super) const LIMIT: Duration = Duration::from_secs(10);

/// The version that has no handshake.
const MODERN: ProtocolVersion = ProtocolVersion::V_2026_07_28;

/// A running MCP session with one server.
pub(super) type Session = RunningService<RoleClient, ClientConfig>;

/// What the client says about itself. The version is the one it initializes with.
pub(super) fn client() -> ClientConfig {
    let gobby = Implementation::new("gobby", env!("CARGO_PKG_VERSION"));
    ClientConfig::new(ClientCapabilities::default(), gobby)
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
}

/// Probes the server behind `transport` and completes the handshake if it needs one.
pub(super) async fn connect<T>(transport: T) -> Option<Session>
where
    T: Transport<RoleClient> + 'static,
{
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![MODERN],
        legacy_version: None,
    };
    let probed = Probed {
        transport,
        probes: Vec::new(),
        open: false,
    };
    serve_client_with_lifecycle(client(), probed, lifecycle)
        .await
        .ok()
}

/// The answer that makes rmcp initialize the server.
pub(super) fn refused(probe: RequestId) -> ServerJsonRpcMessage {
    let error = ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "no server/discover", None);
    ServerJsonRpcMessage::error(error, Some(probe))
}

/// A transport whose answers to the probe are judged as Python's MCP client judges them.
struct Probed<T> {
    transport: T,
    /// The id of every probe sent.
    probes: Vec<RequestId>,
    /// True until another request follows the last probe.
    open: bool,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for Probed<T> {
    type Error = T::Error;

    fn name() -> Cow<'static, str> {
        T::name()
    }

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let ClientJsonRpcMessage::Request(sent) = &message {
            self.open = matches!(sent.request, ClientRequest::DiscoverRequest(_));
            if self.open {
                self.probes.push(sent.id.clone());
            }
        }
        self.transport.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            let message = self.transport.receive().await?;
            let current = self.probes.last().filter(|_| self.open);
            let answered = match &message {
                ServerJsonRpcMessage::Response(answer) => Some(&answer.id),
                // An error may leave out the id of the request that it answers.
                ServerJsonRpcMessage::Error(answer) => answer.id.as_ref().or(current),
                _ => None,
            };
            let Some(probe) = answered.filter(|id| self.probes.contains(id)) else {
                return Some(message);
            };
            if Some(probe) != current {
                continue;
            }
            return Some(match is_modern(&message, self.probes.len() == 1) {
                true => message,
                false => refused(probe.clone()),
            });
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.transport.close()
    }
}

/// Whether `answer` proves a server that must not be initialized: it speaks [`MODERN`], or it
/// refuses that version and names none with a handshake. Only the `first` probe is repeated when
/// the server refuses [`MODERN`] and names it all the same.
fn is_modern(answer: &ServerJsonRpcMessage, first: bool) -> bool {
    match answer {
        ServerJsonRpcMessage::Response(answer) => match &answer.result {
            ServerResult::DiscoverResult(result) => result.supported_versions.contains(&MODERN),
            _ => false,
        },
        ServerJsonRpcMessage::Error(answer)
            if answer.error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION =>
        {
            supported(answer.error.data.as_ref()).is_some_and(|versions| {
                let named = |version: &ProtocolVersion| versions.contains(&version.as_str());
                let mut known = ProtocolVersion::KNOWN_VERSIONS.iter();
                (first && named(&MODERN))
                    || !known.any(|known| known.has_initialize() && named(known))
            })
        }
        _ => false,
    }
}

/// The versions an unsupported-version error names, or `None` when its data is malformed.
fn supported(data: Option<&Value>) -> Option<Vec<&str>> {
    let data = data?;
    data.get("requested")?.as_str()?;
    let versions = data.get("supported")?.as_array()?;
    versions.iter().map(Value::as_str).collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rmcp::RoleClient;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};

    use super::{LIMIT, connect};

    /// The server is initialized after the limit, and its late answer to the probe, even a modern
    /// one, does not end the connect.
    #[tokio::test(start_paused = true)]
    async fn a_late_answer_to_the_probe_is_dropped() {
        let (ours, theirs) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let (read, mut write) = split(theirs);
            let mut lines = BufReader::new(read).lines();
            let mut methods = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let message: Value = serde_json::from_str(&line).expect("a JSON-RPC message");
                let method = message["method"].as_str().expect("a method").to_owned();
                let result = match method.as_str() {
                    "server/discover" => {
                        tokio::time::sleep(LIMIT + Duration::from_millis(500)).await;
                        Some(json!({
                            "resultType": "complete",
                            "supportedVersions": ["2026-07-28"],
                            "capabilities": {},
                            "ttlMs": 0,
                            "cacheScope": "private",
                        }))
                    }
                    "initialize" => Some(json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "slow", "version": "1"},
                    })),
                    _ => None,
                };
                methods.push(method);
                if let Some(result) = result {
                    let answer = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                    let answer = format!("{answer}\n");
                    write.write_all(answer.as_bytes()).await.expect("an answer");
                }
            }
            methods
        });
        let (read, write) = split(ours);

        let transport = AsyncRwTransport::<RoleClient, _, _>::new_client(read, write);
        let session = connect(transport).await.expect("the server is connected");
        session.cancel().await.expect("the session ends");

        let methods = server.await.expect("the server ends");
        assert_eq!(methods.first().map(String::as_str), Some("server/discover"));
        assert!(methods.iter().any(|method| method == "initialize"));
    }
}
