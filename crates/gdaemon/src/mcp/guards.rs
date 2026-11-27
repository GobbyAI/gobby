//! The MCP SDK's `/mcp` transport checks as pure verdicts over the request head and body.
//!
//! Each function answers what the SDK would answer for the same request: [`Verdict::Pass`],
//! or the status, content type and body the SDK sends ([`SdkAnswer`]). The gateway reads a
//! verdict only as "pass" or "not pass", to decide whether a request may be served natively;
//! a request that does not pass is relayed and Python answers it.
//!
//! The host allowance follows Python's app factory: the Host and Origin checks run only on a
//! loopback bind (`127.0.0.1`, `localhost` or `::1`, exactly), over the SDK's loopback forms
//! plus the configured hosts, and, while `/mcp` is exposed, this node's Tailscale name.
//!
//! Every function here is still a placeholder that answers an inert value; the checks
//! themselves are not ported yet.

use axum::http::{HeaderMap, Method};
use serde_json::{Map, Value};

use super::surface::GatewayMount;

/// Which SDK transport a request's `mcp-protocol-version` header routes it to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    /// No header, or a version the `initialize` handshake negotiates: the session transport.
    Handshake,
    /// Any other value: the per-request envelope transport, which the gateway never serves.
    Envelope,
}

/// The body of an answer the SDK gives instead of serving the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerBody {
    /// No body.
    Empty,
    /// A plain-text body.
    Text(String),
    /// A JSON-RPC error object with a null id.
    Rpc {
        /// The JSON-RPC error code.
        code: i64,
        /// The error message.
        message: String,
    },
}

/// An answer the SDK gives instead of serving the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkAnswer {
    /// The HTTP status.
    pub status: u16,
    /// The `content-type` header, when the SDK sends one.
    pub content_type: Option<&'static str>,
    /// The `allow` header, when the SDK sends one.
    pub allow: Option<&'static str>,
    /// The body.
    pub body: AnswerBody,
}

/// What the SDK does with a request: serve it, or answer it without serving it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The request reaches the SDK's request handler.
    Pass,
    /// The SDK answers this instead.
    Answer(SdkAnswer),
}

/// A JSON-RPC message the SDK accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A request, with its id and method.
    Request {
        /// The request id.
        id: Value,
        /// The method name.
        method: String,
    },
    /// A notification, with its method.
    Notification {
        /// The method name.
        method: String,
    },
    /// A response or an error from the client.
    Response,
}

/// The Host and Origin allowance of a loopback bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPolicy {
    hosts: Vec<String>,
    origins: Vec<String>,
}

impl HostPolicy {
    /// The allowance for `bind_host` with `admitted` hosts, or none when the bind is not
    /// loopback, where neither check runs.
    pub fn for_bind(_bind_host: &str, _admitted: &[String]) -> Option<Self> {
        Some(Self {
            hosts: Vec::new(),
            origins: Vec::new(),
        })
    }

    /// The Host values the allowance accepts, `host:*` port wildcards included.
    pub fn allowed_hosts(&self) -> &[String] {
        &self.hosts
    }

    /// The Origin values the allowance accepts, `scheme://host:*` port wildcards included.
    pub fn allowed_origins(&self) -> &[String] {
        &self.origins
    }
}

/// Whether `/mcp` is exposed beyond this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExposureMode {
    /// Not exposed.
    Off,
    /// Served to the tailnet.
    Tailnet,
    /// Served to the tailnet and published publicly.
    Funnel,
}

/// The `mcp_exposure` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exposure {
    /// The exposure mode.
    pub mode: ExposureMode,
    /// The HTTPS port `/mcp` is exposed on.
    pub port: u16,
}

impl Exposure {
    /// The exposure the active configuration values name, with the defaults for absent keys.
    pub fn from_values(_values: &Map<String, Value>) -> Self {
        Self {
            mode: ExposureMode::Off,
            port: 443,
        }
    }
}

/// The configured `mcp_allowed_hosts` of the active configuration values.
pub fn configured_hosts(_values: &Map<String, Value>) -> Vec<String> {
    Vec::new()
}

/// The admitted hosts: `configured`, plus this node's name while `/mcp` is exposed, with its
/// port unless that is 443. `node_name` is asked only when exposed, and a name it cannot
/// read admits only `configured`.
pub fn admitted_hosts(
    configured: &[String],
    _exposure: Exposure,
    _node_name: &mut dyn FnMut() -> Option<String>,
) -> Vec<String> {
    configured.to_vec()
}

/// The admitted hosts a listener reads once when it starts, from the active configuration
/// values, or none for a mount that serves nothing natively. `node_name` is asked only for
/// the native mount with exposure on.
pub fn listener_hosts(
    _mount: GatewayMount,
    _values: &Map<String, Value>,
    _node_name: &mut dyn FnMut() -> Option<String>,
) -> Option<Vec<String>> {
    None
}

/// The transport `headers` route a request to.
pub fn era(_headers: &HeaderMap) -> Era {
    Era::Handshake
}

/// The SDK's first POST check: a `content-type` that starts with `application/json`, case
/// ignored.
pub fn content_type_prefix(_headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// The Host check under `policy`; with no policy it does not run.
pub fn host(_policy: Option<&HostPolicy>, _headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// The Origin check under `policy`; with no policy it does not run.
pub fn origin(_policy: Option<&HostPolicy>, _headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// The `accept` check for `method`: a POST must accept JSON and an event stream, a GET an
/// event stream.
pub fn accept(_method: &Method, _headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// The SDK's strict POST media-type check: `application/json` exactly, parameters allowed.
pub fn media_type(_headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// The body parsed and validated as one JSON-RPC message.
pub fn message(_body: &[u8]) -> Result<Message, SdkAnswer> {
    Ok(Message::Response)
}

/// The presence check on `mcp-session-id`.
pub fn session_id(_headers: &HeaderMap) -> Verdict {
    Verdict::Pass
}

/// Every check of the session transport, in the SDK's order, for one request whose body is
/// within the size limit.
pub fn legacy(
    _policy: Option<&HostPolicy>,
    _method: &Method,
    _headers: &HeaderMap,
    _body: &[u8],
) -> Verdict {
    Verdict::Pass
}
