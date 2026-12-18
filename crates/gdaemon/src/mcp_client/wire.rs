//! Wire types the external-MCP pool shares with its callers and, later, node commands.
//!
//! A [`ServerSpec`] is always fully resolved: secret references and OAuth tokens are already
//! values. Resolved header and env values are secrets, so the hand-written `Debug` impls print
//! header names and env keys only. No request `Debug` prints tool argument values, a URL or a
//! resource URI.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// How the pool reaches a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Stdio,
    Http,
    Sse,
}

/// One server's resolved launch or dial description, keyed by the server's id.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSpec {
    /// The server row's UUID; the pool keys its connection by it.
    pub id: String,
    pub transport: Transport,
    /// The stdio program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// The stdio child's environment entries, values resolved.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_hook: Option<String>,
    /// The template's stored `runtime_launch` declaration, unvalidated. The launch checks it
    /// before any process starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_launch: Option<Value>,
    /// The HTTP or SSE endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// HTTP request headers, values resolved.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The budget for one connect, retries included.
    pub connect_timeout_ms: u64,
}

impl fmt::Debug for ServerSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerSpec")
            .field("id", &self.id)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("runtime_hook", &self.runtime_hook.is_some())
            .field("runtime_launch", &self.runtime_launch.is_some())
            .field("url", &self.url.is_some())
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .finish()
    }
}

/// The MCP operation a request runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpOp {
    ListTools,
    CallTool,
    ReadResource,
}

/// One pool request. `tool` and `arguments` serve `call_tool`; `uri` serves `read_resource`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpRequest {
    /// The caller's id for this call; `Pool::cancel` names it.
    pub call_id: String,
    pub op: McpOp,
    pub server: ServerSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// The whole budget, connect included. Zero answers `timeout` before any connect.
    pub timeout_ms: u64,
}

impl fmt::Debug for McpRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpRequest")
            .field("call_id", &self.call_id)
            .field("op", &self.op)
            .field("server", &self.server)
            .field("tool", &self.tool)
            .field(
                "argument_keys",
                &self
                    .arguments
                    .as_ref()
                    .map(|map| map.keys().collect::<Vec<_>>()),
            )
            .field("uri", &self.uri.is_some())
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// Why a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpErrorCode {
    InvalidRequest,
    ConnectFailed,
    /// Carries `recovery_in_ms`.
    CircuitOpen,
    /// Carries `www_authenticate` when the server sent one.
    Unauthorized,
    Timeout,
    Cancelled,
    TransportClosed,
    /// Carries `rpc_code`, and the upstream `data` when present, unchanged.
    ServerError,
    ResultTooLarge,
}

/// A failed request's error. Upstream message and data pass through unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpError {
    pub code: McpErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_in_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub www_authenticate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl McpError {
    /// An error with only a code and a message.
    pub fn new(code: McpErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            recovery_in_ms: None,
            www_authenticate: None,
            rpc_code: None,
            data: None,
        }
    }
}

/// A request's answer. It serializes as `{"ok": true, "result": .., "connected": ..}` or
/// `{"ok": false, "error": {..}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "RawReply", try_from = "RawReply")]
pub enum McpReply {
    /// The upstream result object, unchanged. `connected` is whether the pool still holds a
    /// live connection to the server once the reply is made.
    Ok {
        result: Value,
        connected: bool,
    },
    Err(McpError),
}

#[derive(Serialize, Deserialize)]
struct RawReply {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<McpError>,
}

impl From<McpReply> for RawReply {
    fn from(reply: McpReply) -> Self {
        match reply {
            McpReply::Ok { result, connected } => Self {
                ok: true,
                result: Some(result),
                connected: Some(connected),
                error: None,
            },
            McpReply::Err(error) => Self {
                ok: false,
                result: None,
                connected: None,
                error: Some(error),
            },
        }
    }
}

impl TryFrom<RawReply> for McpReply {
    type Error = &'static str;

    fn try_from(raw: RawReply) -> Result<Self, Self::Error> {
        match (raw.ok, raw.result, raw.connected, raw.error) {
            (true, Some(result), Some(connected), None) => Ok(Self::Ok { result, connected }),
            (false, None, None, Some(error)) => Ok(Self::Err(error)),
            _ => Err("an ok reply carries result and connected; a failed one carries error"),
        }
    }
}
