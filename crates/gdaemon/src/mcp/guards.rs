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
//! Headers are read as the SDK reads them: the first value of a name only, latin-1 decoded.
//! Wherever this port and the SDK could part ways, the port answers "not pass", so a
//! request it passes is one the SDK serves:
//! - a port wildcard (`host:*`) admits only a port of digits, where the SDK admits any
//!   `host:` prefix;
//! - the body is parsed by serde_json, which refuses a few texts the SDK's parser accepts
//!   (`NaN` and `Infinity` tokens, nesting past its depth limit, an integer too large for a
//!   float), and reads an integer beyond 64 bits as a float, so such an id is not a request
//!   id here. An error code beyond 64 bits is told apart by its own text instead: written
//!   as an integer it reads, and written as a float it does not, as the SDK reads both.
//!
//! Nothing here logs: a refused Host or Origin value is never written anywhere.

use std::collections::BTreeMap;

use axum::http::{HeaderMap, Method};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::session::SESSION_HEADER;
use super::surface::GatewayMount;

/// The header the SDK routes a request's era on.
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// The protocol versions the `initialize` handshake negotiates.
const HANDSHAKE: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

pub(super) fn negotiate(offer: &str) -> &str {
    if HANDSHAKE.contains(&offer) {
        offer
    } else {
        HANDSHAKE[3]
    }
}

/// The bind hosts on which the SDK checks Host and Origin, compared exactly.
const LOOPBACK_BINDS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// The Host values the SDK allows on a loopback bind.
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1:*", "localhost:*", "[::1]:*"];

/// The Origin values the SDK allows on a loopback bind.
const LOOPBACK_ORIGINS: [&str; 3] = ["http://127.0.0.1:*", "http://localhost:*", "http://[::1]:*"];

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

/// The port an exposure uses when none is configured, and the one a Host omits.
const HTTPS_PORT: u16 = 443;

/// JSON-RPC error codes the SDK answers with.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const INVALID_PARAMS: i64 = -32602;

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
    pub fn for_bind(bind_host: &str, admitted: &[String]) -> Option<Self> {
        if !LOOPBACK_BINDS.contains(&bind_host) {
            return None;
        }
        let hosts = LOOPBACK_HOSTS
            .iter()
            .map(|host| (*host).to_owned())
            .chain(admitted.iter().cloned())
            .collect();
        let origins = LOOPBACK_ORIGINS
            .iter()
            .map(|origin| (*origin).to_owned())
            .chain(admitted.iter().map(|host| format!("https://{host}")))
            .collect();
        Some(Self { hosts, origins })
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
    /// A mode of the wrong kind or an unknown mode reads as off, which admits no further
    /// host. The port is read as Python's configuration coerces it, by the same lax integer
    /// the SDK reads an error code with: an integer, a boolean, a whole float or a numeric
    /// string. A port that configuration refuses (another kind, a fraction, zero, above
    /// 65535) reads as 443 and keeps the mode, so a tailnet or funnel mode still admits the
    /// node name, without a port.
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let mode = match values.get("mcp_exposure.mode").and_then(Value::as_str) {
            Some("tailnet") => ExposureMode::Tailnet,
            Some("funnel") => ExposureMode::Funnel,
            _ => ExposureMode::Off,
        };
        Self {
            mode,
            port: exposure_port(values, "mcp_exposure.port"),
        }
    }
}

/// The port that `key` records, read as [`Exposure::from_values`] describes.
pub(crate) fn exposure_port(values: &Map<String, Value>, key: &str) -> u16 {
    values
        .get(key)
        .and_then(lax_integer)
        .and_then(|port| match port {
            LaxInteger::Fits(port) => u16::try_from(port).ok(),
            LaxInteger::Beyond => None,
        })
        .filter(|port| *port != 0)
        .unwrap_or(HTTPS_PORT)
}

/// The configured `mcp_allowed_hosts` of the active configuration values, or none when the
/// value is not a list of strings.
pub fn configured_hosts(values: &Map<String, Value>) -> Vec<String> {
    values
        .get("mcp_allowed_hosts")
        .and_then(Value::as_array)
        .and_then(|hosts| {
            hosts
                .iter()
                .map(|host| host.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
        })
        .unwrap_or_default()
}

/// The admitted hosts: `configured`, plus this node's name while `/mcp` is exposed, with its
/// port unless that is 443. `node_name` is asked only when exposed, and a name it cannot
/// read admits only `configured`.
pub fn admitted_hosts(
    configured: &[String],
    exposure: Exposure,
    node_name: &mut dyn FnMut() -> Option<String>,
) -> Vec<String> {
    let mut hosts = configured.to_vec();
    if exposure.mode == ExposureMode::Off {
        return hosts;
    }
    if let Some(name) = node_name() {
        hosts.push(if exposure.port == HTTPS_PORT {
            name
        } else {
            format!("{name}:{}", exposure.port)
        });
    }
    hosts
}

/// The admitted hosts a listener reads once when it starts, from the active configuration
/// values, or none for a mount that serves nothing natively. `node_name` is asked only for
/// the native mount with exposure on.
pub fn listener_hosts(
    mount: GatewayMount,
    values: &Map<String, Value>,
    node_name: &mut dyn FnMut() -> Option<String>,
) -> Option<Vec<String>> {
    match mount {
        GatewayMount::Proxy => None,
        GatewayMount::Native => Some(admitted_hosts(
            &configured_hosts(values),
            Exposure::from_values(values),
            node_name,
        )),
    }
}

/// The first value of `name`, latin-1 decoded, as Starlette reads a header.
fn first(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.as_bytes().iter().copied().map(char::from).collect())
}

fn text(status: u16, body: &str) -> Verdict {
    Verdict::Answer(SdkAnswer {
        status,
        content_type: None,
        allow: None,
        body: AnswerBody::Text(body.to_owned()),
    })
}

fn rpc_answer(status: u16, code: i64, message: String) -> SdkAnswer {
    SdkAnswer {
        status,
        content_type: Some(JSON),
        allow: None,
        body: AnswerBody::Rpc { code, message },
    }
}

fn rpc(status: u16, message: &str) -> Verdict {
    Verdict::Answer(rpc_answer(status, INVALID_REQUEST, message.to_owned()))
}

/// Whether `value` is one of `entries`: exactly, or under a `:*` entry with a port of digits.
fn allowed(entries: &[String], value: &str) -> bool {
    let digits = |port: &str| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
    entries.iter().any(|entry| entry == value)
        || entries.iter().any(|entry| {
            entry.strip_suffix(":*").is_some_and(|base| {
                value
                    .strip_prefix(base)
                    .and_then(|rest| rest.strip_prefix(':'))
                    .is_some_and(digits)
            })
        })
}

/// The transport `headers` route a request to.
pub fn era(headers: &HeaderMap) -> Era {
    match headers.get(PROTOCOL_HEADER) {
        None => Era::Handshake,
        Some(value)
            if HANDSHAKE
                .iter()
                .any(|known| known.as_bytes() == value.as_bytes()) =>
        {
            Era::Handshake
        }
        Some(_) => Era::Envelope,
    }
}

/// The SDK's first POST check: a `content-type` that starts with `application/json`, case
/// ignored.
pub fn content_type_prefix(headers: &HeaderMap) -> Verdict {
    match first(headers, "content-type") {
        Some(value) if value.to_lowercase().starts_with(JSON) => Verdict::Pass,
        _ => text(400, "Invalid Content-Type header"),
    }
}

/// The Host check under `policy`; with no policy it does not run.
pub fn host(policy: Option<&HostPolicy>, headers: &HeaderMap) -> Verdict {
    let Some(policy) = policy else {
        return Verdict::Pass;
    };
    match first(headers, "host") {
        Some(value) if !value.is_empty() && allowed(&policy.hosts, &value) => Verdict::Pass,
        _ => text(421, "Invalid Host header"),
    }
}

/// The Origin check under `policy`; with no policy it does not run. An absent or empty
/// Origin passes.
pub fn origin(policy: Option<&HostPolicy>, headers: &HeaderMap) -> Verdict {
    let Some(policy) = policy else {
        return Verdict::Pass;
    };
    match first(headers, "origin") {
        Some(value) if !value.is_empty() && !allowed(&policy.origins, &value) => {
            text(403, "Invalid Origin header")
        }
        _ => Verdict::Pass,
    }
}

/// The `accept` check for `method`: a POST must accept JSON and an event stream, a GET an
/// event stream. Other methods have no such check.
pub fn accept(method: &Method, headers: &HeaderMap) -> Verdict {
    let header = first(headers, "accept").unwrap_or_default();
    let types: Vec<String> = header
        .split(',')
        .map(|entry| {
            entry
                .trim()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        })
        .collect();
    let any = types.iter().any(|kind| kind == "*/*");
    let has = |exact: &str, wildcard: &str| {
        any || types.iter().any(|kind| kind == exact || kind == wildcard)
    };
    let json = has(JSON, "application/*");
    let sse = has(SSE, "text/*");
    if *method == Method::POST && !(json && sse) {
        rpc(
            406,
            "Not Acceptable: Client must accept both application/json and text/event-stream",
        )
    } else if *method == Method::GET && !sse {
        rpc(406, "Not Acceptable: Client must accept text/event-stream")
    } else {
        Verdict::Pass
    }
}

/// The SDK's strict POST media-type check: `application/json` exactly, parameters allowed.
pub fn media_type(headers: &HeaderMap) -> Verdict {
    let header = first(headers, "content-type").unwrap_or_default();
    let essence = header.split(';').next().unwrap_or_default();
    if essence.split(',').any(|part| part.trim() == JSON) {
        Verdict::Pass
    } else {
        rpc(
            415,
            "Unsupported Media Type: Content-Type must be application/json",
        )
    }
}

/// A request id the SDK accepts: an integer (never a boolean or a float) or a string.
fn request_id(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_i64() || number.is_u64(),
        Value::String(_) => true,
        _ => false,
    }
}

/// An integer the SDK's lax integer reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaxInteger {
    /// One that fits in 64 signed bits.
    Fits(i64),
    /// One beyond 64 signed bits.
    Beyond,
}

/// The most characters the SDK's lax integer reads in a numeric string: the digits after
/// any leading zeros, plus one for a minus sign.
const LAX_INTEGER_LENGTH: usize = 4300;

/// 2^63 as a float: the first float above the signed 64-bit range.
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// The SDK's lax integer reading of a value, or `None` when it refuses the value.
///
/// A boolean reads as 0 or 1. A float reads when it is whole and strictly inside the signed
/// 64-bit range; the SDK refuses any other float. serde_json holds a JSON integer beyond
/// 64 bits as a float too, which the SDK reads, so a float outside the range is refused
/// here and only its text can tell whether it was written as an integer
/// ([`code_written_as_integer`]). A string reads as [`lax_integer_text`] reads it.
fn lax_integer(value: &Value) -> Option<LaxInteger> {
    match value {
        Value::Bool(flag) => Some(LaxInteger::Fits(i64::from(*flag))),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return Some(LaxInteger::Fits(integer));
            }
            if number.is_u64() {
                return Some(LaxInteger::Beyond);
            }
            let float = number.as_f64()?;
            // Whole and strictly inside the signed 64-bit range, so the cast is exact.
            (float.fract() == 0.0 && float > -TWO_POW_63 && float < TWO_POW_63)
                .then_some(LaxInteger::Fits(float as i64))
        }
        Value::String(text) => lax_integer_text(text),
        _ => None,
    }
}

/// The SDK's lax integer reading of a numeric string, or `None` when it refuses the string.
///
/// The string is trimmed of whitespace and may carry one `+` or `-` sign. Its digits are
/// ASCII only, and it starts and ends with one. After a leading zero any run of zeros and
/// underscores is skipped; past that point an underscore stands alone between two digits. A
/// fraction is a `.` and at least one zero, with nothing after them. The digits after any
/// leading zeros, plus one for a minus sign, number at most [`LAX_INTEGER_LENGTH`].
fn lax_integer_text(text: &str) -> Option<LaxInteger> {
    let text = text.trim();
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let whole = match unsigned.split_once('.') {
        None => unsigned,
        Some((whole, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0') =>
        {
            whole
        }
        Some(_) => return None,
    };
    let bytes = whole.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_digit)
        || !bytes.last().is_some_and(u8::is_ascii_digit)
    {
        return None;
    }
    let significant = whole.trim_start_matches(['0', '_']);
    let groups_are_digits = significant
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if !significant.is_empty() && !groups_are_digits {
        return None;
    }
    let digits: String = significant.chars().filter(|c| *c != '_').collect();
    if usize::from(negative) + digits.len().max(1) > LAX_INTEGER_LENGTH {
        return None;
    }
    if digits.is_empty() {
        return Some(LaxInteger::Fits(0));
    }
    let signed = if negative {
        format!("-{digits}")
    } else {
        digits
    };
    Some(signed.parse().map_or(LaxInteger::Beyond, LaxInteger::Fits))
}

/// Whether the body's `error.code` is written as a JSON integer, read from the code's own
/// text: serde_json holds an integer beyond 64 bits as a float, as it holds a float literal.
/// Members are read as serde_json reads them into a [`Value`], so a repeated name keeps its
/// last value.
fn code_written_as_integer(body: &[u8]) -> bool {
    let member = |text: &[u8], name: &str| {
        serde_json::from_slice::<BTreeMap<String, &RawValue>>(text)
            .ok()
            .and_then(|members| members.get(name).map(|raw| raw.get().to_owned()))
    };
    member(body, "error")
        .and_then(|error| member(error.as_bytes(), "code"))
        .is_some_and(|code| !code.contains(['.', 'e', 'E']))
}

/// The SDK's error member: an object with an integer code and a string message. A code
/// serde_json holds only as a float reads when `body` writes it as an integer.
fn error_member(value: Option<&Value>, body: &[u8]) -> bool {
    let Some(Value::Object(error)) = value else {
        return false;
    };
    let code = error.get("code").is_some_and(|code| {
        lax_integer(code).is_some() || (code.is_f64() && code_written_as_integer(body))
    });
    code && error.get("message").is_some_and(Value::is_string)
}

/// The SDK's reading of one JSON-RPC message. When the body fits more than one shape the
/// SDK takes the one that sets the most fields, counting an error member's own fields, so
/// a valid error wins over a request, and a request over a result or a notification.
fn classify(value: &Value, body: &[u8]) -> Option<Message> {
    let Value::Object(map) = value else {
        return None;
    };
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    let id = map.get("id");
    let method = map.get("method").and_then(Value::as_str);
    let params = matches!(
        map.get("params"),
        None | Some(Value::Null) | Some(Value::Object(_))
    );
    if id.is_some_and(|id| id.is_null() || request_id(id)) && error_member(map.get("error"), body) {
        return Some(Message::Response);
    }
    if let (Some(id), Some(method)) = (id, method)
        && request_id(id)
        && params
    {
        return Some(Message::Request {
            id: id.clone(),
            method: method.to_owned(),
        });
    }
    if let Some(method) = method
        && params
    {
        return Some(Message::Notification {
            method: method.to_owned(),
        });
    }
    if id.is_some_and(request_id) && map.get("result").is_some_and(Value::is_object) {
        return Some(Message::Response);
    }
    None
}

/// The body parsed and validated as one JSON-RPC message.
pub fn message(body: &[u8]) -> Result<Message, SdkAnswer> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| rpc_answer(400, PARSE_ERROR, format!("Parse error: {error}")))?;
    classify(&value, body).ok_or_else(|| {
        rpc_answer(
            400,
            INVALID_PARAMS,
            "Validation error: not a single JSON-RPC request, notification, response or error"
                .to_owned(),
        )
    })
}

/// The presence check on `mcp-session-id`; an empty value counts as absent.
pub fn session_id(headers: &HeaderMap) -> Verdict {
    match first(headers, SESSION_HEADER) {
        Some(value) if !value.is_empty() => Verdict::Pass,
        _ => rpc(400, "Bad Request: Missing session ID"),
    }
}

/// Returns the answer of a check that does not pass.
macro_rules! check {
    ($verdict:expr) => {
        if let Verdict::Answer(answer) = $verdict {
            return Verdict::Answer(answer);
        }
    };
}

/// Every check of the session transport, in the SDK's order, for one request whose body is
/// within the size limit.
pub fn legacy(
    policy: Option<&HostPolicy>,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
) -> Verdict {
    if *method == Method::POST {
        check!(content_type_prefix(headers));
    }
    check!(host(policy, headers));
    check!(origin(policy, headers));
    match *method {
        Method::POST => {
            check!(accept(method, headers));
            check!(media_type(headers));
            let message = match message(body) {
                Ok(message) => message,
                Err(answer) => return Verdict::Answer(answer),
            };
            let initialize =
                matches!(&message, Message::Request { method, .. } if method == "initialize");
            if !initialize {
                check!(session_id(headers));
            }
            if matches!(message, Message::Request { .. }) {
                Verdict::Pass
            } else {
                Verdict::Answer(SdkAnswer {
                    status: 202,
                    content_type: Some(JSON),
                    allow: None,
                    body: AnswerBody::Empty,
                })
            }
        }
        Method::GET => {
            check!(accept(method, headers));
            check!(session_id(headers));
            Verdict::Pass
        }
        Method::DELETE => {
            check!(session_id(headers));
            Verdict::Pass
        }
        _ => Verdict::Answer(SdkAnswer {
            status: 405,
            content_type: Some(JSON),
            allow: Some("GET, POST, DELETE"),
            body: AnswerBody::Rpc {
                code: INVALID_REQUEST,
                message: "Method Not Allowed".to_owned(),
            },
        }),
    }
}
