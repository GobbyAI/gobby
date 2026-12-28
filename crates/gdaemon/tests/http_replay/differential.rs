//! Differential mode.
//!
//! One case runs twice: once through the front door with the proxy backend for its family, and
//! once with the native backend of that family. Both legs are normalized into comparison
//! documents (`compare.rs`). Equal documents give `match`; otherwise the verdict is `diff` with the
//! first differing pointer. A family without a native backend gives `no-native-backend` and runs
//! no leg. Every verdict is appended to `differential.jsonl` under the home.
//!
//! Scope of a leg: the response is observed over HTTP. The `db_delta` and side-effect values of
//! each leg come from the caller (`Extras`), because their observers need a database or a
//! listener that only the full-daemon leg has. No native family writes yet. Each leg expands the
//! request's base64url-JSON and large-body placeholders before it is sent and contracts what it
//! observes through the same pair a self-replay uses (`body_placeholders.rs`).

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_test_support::corpus_v2::{RESPONSE_HEADER_ALLOWLIST, is_json, request_target};
use gobby_test_support::listeners::{bind_loopback, local_addr};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::common::{close_read_client, serve_http1_with_close_trace};

use super::backend::{
    Backends, Leg, NO_NATIVE_BACKEND, native_family, start_listener_task, stub_target_task,
};
use super::body_placeholders::{contract_body_placeholders, expand_body_placeholders};
use super::compare::{first_difference, normalized_document};
use super::corpus::{Case, Kind};
use super::corpus_pilot::{MULTIPART_KEY, multipart_body};
use super::normalize::{NormalizeError, Window};
use super::{Replay, classify, mcp_session, mcp_stdio, no_waivers};

/// The longest a leg may take to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The response header prefix a case keeps when it sets `cors_headers` (Python
/// `http_corpus.CORS_HEADER_PREFIX`).
const CORS_HEADER_PREFIX: &str = "access-control-";

/// The file every verdict line is appended to, under the home.
pub const DIFFERENTIAL_FILE: &str = "differential.jsonl";

/// The outcome of one differential run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The normalized legs are equal.
    Match,
    /// The legs differ first at this RFC 6901 pointer of the comparison document.
    Diff { pointer: String },
    /// The family has no native backend, so no leg ran.
    NoNativeBackend,
    /// The native leg's request reached the proxy target: the native family did not answer the
    /// path itself, so the legs show no native parity and the run is never a match.
    NativeFallthrough,
}

impl Verdict {
    /// The outcome name written to `differential.jsonl`.
    pub fn outcome(&self) -> &'static str {
        match self {
            Verdict::Match => "match",
            Verdict::Diff { .. } => "diff",
            Verdict::NoNativeBackend => NO_NATIVE_BACKEND,
            Verdict::NativeFallthrough => NATIVE_FALLTHROUGH,
        }
    }
}

/// The outcome name a native leg that reached the proxy target writes.
pub const NATIVE_FALLTHROUGH: &str = "native-fallthrough";

/// What one leg produced: the observed response and the observed `db_delta` and side-effect
/// values, in the recorded shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observation {
    pub response: Value,
    pub db_delta: Vec<Value>,
    pub side_effects: Vec<Value>,
}

/// The values a leg's observer supplies: each `db_delta` entry as `db_delta::table_delta` returns
/// it (already normalized), and each side-effect entry's raw captures.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extras {
    pub db_delta: Vec<Value>,
    pub side_effects: Vec<Value>,
}

/// A differential run that cannot give a verdict.
#[derive(Debug)]
pub enum DifferentialError {
    /// Only HTTP cases have a driver request in this package.
    Unsupported { case: String, kind: Kind },
    /// A normalizer fails the case.
    Normalize(NormalizeError),
    /// The verdict file or a leg's socket failed.
    Io(std::io::Error),
    /// The case or a leg lacks what the run needs.
    Shape(String),
}

impl fmt::Display for DifferentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DifferentialError::Unsupported { case, kind } => {
                write!(f, "{case}: differential mode runs HTTP cases, not {kind:?}")
            }
            DifferentialError::Normalize(error) => write!(f, "{error}"),
            DifferentialError::Io(error) => write!(f, "{error}"),
            DifferentialError::Shape(detail) => write!(f, "{detail}"),
        }
    }
}

impl Error for DifferentialError {}

/// Compare the two legs of one case. The proxy leg is the expected side; the native leg is the
/// actual side. Both are normalized with the case's masks and normalizers first.
pub fn compare_legs(
    case: &Case,
    window: &Window,
    proxy: &Observation,
    native: &Observation,
) -> Result<Verdict, DifferentialError> {
    let expected = normalized_document(
        case,
        &proxy.response,
        &proxy.db_delta,
        &proxy.side_effects,
        window,
    )
    .map_err(DifferentialError::Normalize)?;
    let actual = normalized_document(
        case,
        &native.response,
        &native.db_delta,
        &native.side_effects,
        window,
    )
    .map_err(DifferentialError::Normalize)?;
    Ok(match first_difference(&expected, &actual) {
        Some(pointer) => Verdict::Diff { pointer },
        None => Verdict::Match,
    })
}

/// Send the case's request to one front door whose family uses `backend`, and observe the leg.
pub async fn run_leg(
    case: &Case,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    backend: RouteBackend,
    target: SocketAddr,
    home: &Path,
    extras: Extras,
) -> Result<Observation, DifferentialError> {
    if !mcp_session::differential_admits(case) {
        return Err(DifferentialError::Unsupported {
            case: case.name.clone(),
            kind: case.kind,
        });
    }
    if case.kind == Kind::Mcp {
        return mcp_session::session_leg(case, families, backend, target, home, extras).await;
    }
    let request = case
        .request
        .as_ref()
        .ok_or_else(|| shape(format!("{} has no request", case.name)))?;
    // A leg serves no recording, so only the request's placeholders expand.
    let (request, _, lengths) = expand_body_placeholders(request, Value::Null)
        .map_err(|error| shape(format!("{}: {}", case.name, error.0)))?;
    let backends = Backends::new([(case.family.as_str(), backend)]);
    let (addr, listener) = start_listener_task(families, &backends, target, home).await;
    let _listener = Leg(vec![listener]);
    Ok(Observation {
        response: contract_body_placeholders(
            super::platform_http::send_case(addr, &request, case).await?,
            &lengths,
            &case.b64json_answers,
        ),
        db_delta: extras.db_delta,
        side_effects: extras.side_effects,
    })
}

/// Run one case through the proxy and native legs of its family, compare, and append the verdict
/// to `home/differential.jsonl`.
pub async fn run_differential(
    case: &Case,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    target: SocketAddr,
    home: &Path,
    window: &Window,
    proxy: Extras,
    native: Extras,
) -> Result<Verdict, DifferentialError> {
    if !mcp_session::differential_admits(case) {
        return Err(DifferentialError::Unsupported {
            case: case.name.clone(),
            kind: case.kind,
        });
    }
    let verdict = if mcp_stdio::admits(case) {
        let observation = mcp_stdio::observe(case, window, Some(target))
            .await
            .map_err(|error| shape(error.to_string()))?;
        match classify(case, &no_waivers(), &observation, window)
            .map_err(|error| shape(error.to_string()))?
        {
            Replay::Match => Verdict::Match,
            Replay::Diff { pointer } => Verdict::Diff { pointer },
            verdict => {
                return Err(shape(format!(
                    "unexpected stdio replay verdict {verdict:?}"
                )));
            }
        }
    } else if native_family(families, &case.family).is_err() {
        Verdict::NoNativeBackend
    } else {
        let proxied = run_leg(case, families, RouteBackend::Proxy, target, home, proxy).await?;
        // The native leg's proxy target is a tripwire. A request that reaches it was not answered
        // by the native family, so the legs show no native parity.
        let (tripwire, reached, task) = stub_target_task().await;
        let native_leg =
            run_leg(case, families, RouteBackend::Native, tripwire, home, native).await;
        task.abort();
        let native_leg = native_leg?;
        if reached.lock().expect("tripwire").is_empty() {
            compare_legs(case, window, &proxied, &native_leg)?
        } else {
            Verdict::NativeFallthrough
        }
    };
    append_line(home, &record_line(case, &verdict))?;
    Ok(verdict)
}

/// The line one verdict appends: `{"case", "family", "outcome", "pointer"}`, where `pointer` is
/// the differing pointer for `diff` and `null` otherwise.
pub fn record_line(case: &Case, verdict: &Verdict) -> Value {
    let pointer = match verdict {
        Verdict::Diff { pointer } => Value::String(pointer.clone()),
        _ => Value::Null,
    };
    json!({
        "case": case.name,
        "family": case.family,
        "outcome": verdict.outcome(),
        "pointer": pointer,
    })
}

/// A served stub target: its address, the task that accepts its connections, and the accept and
/// serve results. Dropping it stops accepting; [`RecordedTarget::stop`] also waits for every
/// connection to close and reports the first accept or serve error.
pub struct RecordedTarget {
    pub addr: SocketAddr,
    accept: JoinHandle<()>,
    /// The accept task sends the error that ends it, and each connection task sends its serve
    /// error. The channel closes once the accept task and every connection task it spawned are
    /// gone.
    errors: mpsc::UnboundedReceiver<std::io::Error>,
}

impl RecordedTarget {
    /// Stop accepting, wait for every connection to close, and return the first accept or serve
    /// error. A connection still open after [`TIMEOUT`] is an error too.
    pub async fn stop(mut self) -> std::io::Result<()> {
        self.accept.abort();
        match tokio::time::timeout(TIMEOUT, self.errors.recv()).await {
            Ok(None) => Ok(()),
            Ok(Some(error)) => Err(error),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the recorded target's connections did not close in time",
            )),
        }
    }

    /// Wait until the accept task has ended, as it does once an accept fails, so a test that
    /// stops the target afterwards reads that accept's error instead of aborting the task first.
    pub(super) async fn accept_ended(&self) {
        tokio::time::timeout(TIMEOUT, async {
            while !self.accept.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the accept task ends in time");
    }
}

impl Drop for RecordedTarget {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// What a recorded target accepts its connections from: a bound listener, or in a test one
/// whose accept fails.
pub(super) trait Accept: Send + 'static {
    fn addr(&self) -> std::io::Result<SocketAddr>;
    fn accept(&mut self) -> impl Future<Output = std::io::Result<TcpStream>> + Send;
}

/// A listener whose accept fails once, as an exhausted descriptor table would.
pub(super) struct FailingAccept(pub(super) Option<std::io::Error>);

impl Accept for FailingAccept {
    fn addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
    }

    async fn accept(&mut self) -> std::io::Result<TcpStream> {
        match self.0.take() {
            Some(error) => Err(error),
            None => std::future::pending().await,
        }
    }
}

impl Accept for tokio::net::TcpListener {
    fn addr(&self) -> std::io::Result<SocketAddr> {
        local_addr(self)
    }

    async fn accept(&mut self) -> std::io::Result<TcpStream> {
        tokio::net::TcpListener::accept(self)
            .await
            .map(|(stream, _)| stream)
    }
}

/// Accept connections on `listener` and serve each with `serve` in its own task. An accept
/// error ends accepting and each serve error ends its connection; both are sent to the target's
/// channel instead of being lost in a task nobody awaits.
fn spawn_target<L, F, Fut>(mut listener: L, serve: F) -> RecordedTarget
where
    L: Accept,
    F: Fn(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let addr = listener.addr().expect("recorded target addr");
    let (sender, errors) = mpsc::unbounded_channel();
    let accept = tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = sender.send(error);
                    break;
                }
            };
            let sender = sender.clone();
            let served = serve(stream);
            tokio::spawn(async move {
                if let Err(error) = served.await {
                    let _ = sender.send(error);
                }
            });
        }
    });
    RecordedTarget {
        addr,
        accept,
        errors,
    }
}

/// A recorded target on `listener` whose connections are each served by `serve`, with the accept
/// and serve errors kept for [`RecordedTarget::stop`].
pub(super) fn spawn_listener_target<L, F, Fut>(listener: L, serve: F) -> RecordedTarget
where
    L: Accept,
    F: Fn(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    spawn_target(listener, serve)
}

/// A stub backend that answers every request with the status, content type and body of
/// `recorded`, a v2 or v3 `response` object. This is test scaffolding, not the behaviour under
/// test, so it is real. The caller stops it, so a caller that starts many targets can stop each
/// one, and a connection that fails to serve or close fails the caller's leg.
pub async fn recorded_target_task(recorded: &Value) -> RecordedTarget {
    recorded_target_with_close_trace(recorded, false).await
}

pub(super) async fn recorded_target_with_close_trace(
    recorded: &Value,
    trace_close: bool,
) -> RecordedTarget {
    let content_type = recorded["headers"]["content-type"].as_str();
    let body: Vec<u8> = match &recorded["body"] {
        Value::Null => Vec::new(),
        Value::String(text) if !is_json(content_type) => text.clone().into_bytes(),
        body => serde_json::to_vec(body).expect("serialize recorded body"),
    };
    serve_recorded_with_close_trace(recorded, Vec::new(), body, trace_close).await
}

/// Serve `body` with the status and headers of `recorded`, plus `extra` headers after them.
pub(super) async fn serve_recorded(
    recorded: &Value,
    extra: Vec<(String, String)>,
    body: Vec<u8>,
) -> RecordedTarget {
    serve_recorded_with_close_trace(recorded, extra, body, false).await
}

async fn serve_recorded_with_close_trace(
    recorded: &Value,
    extra: Vec<(String, String)>,
    body: Vec<u8>,
    trace_close: bool,
) -> RecordedTarget {
    let status = u16::try_from(recorded["status"].as_u64().expect("recorded status"))
        .expect("status fits u16");
    let headers: Vec<(String, String)> = recorded["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "content-length" | "transfer-encoding" | "connection"
            )
        })
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .chain(extra)
        .collect();
    let listener = bind_loopback(0).await.expect("bind recorded target");
    spawn_target(listener, move |stream| {
        let headers = headers.clone();
        let body = body.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let headers = headers.clone();
            let body = body.clone();
            async move {
                let _ = request.into_body().collect().await;
                let mut response = Response::builder().status(status);
                for (name, value) in &headers {
                    response = response.header(name.as_str(), value.as_str());
                }
                Ok::<_, Infallible>(
                    response
                        .body(Full::new(Bytes::from(body)))
                        .expect("recorded response"),
                )
            }
        });
        serve_http1_with_close_trace(stream, service, trace_close)
    })
}

fn shape(detail: impl Into<String>) -> DifferentialError {
    DifferentialError::Shape(detail.into())
}

/// Append one verdict line to `home/differential.jsonl`.
fn append_line(home: &Path, line: &Value) -> Result<(), DifferentialError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join(DIFFERENTIAL_FILE))
        .map_err(DifferentialError::Io)?;
    writeln!(file, "{line}").map_err(DifferentialError::Io)
}

/// Send one case request over a fresh connection and read the whole answer. The response is
/// `(status, headers, body)`: a JSON body when its content type is JSON, otherwise its text, and
/// the headers [`parse_response_for_case`] keeps for `cors_headers`.
pub(super) async fn send_request(
    addr: SocketAddr,
    request: &Value,
    cors_headers: bool,
) -> Result<(u16, Map<String, Value>, Value), DifferentialError> {
    parse_response_for_case(&exchange(addr, request).await?, cors_headers)
}

/// Send one case request over a fresh connection and return the whole raw answer.
pub(super) async fn exchange(
    addr: SocketAddr,
    request: &Value,
) -> Result<Vec<u8>, DifferentialError> {
    let method = request["method"]
        .as_str()
        .ok_or_else(|| shape("request has no method"))?;
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n",
        request_target(request)
    );
    for (name, value) in request["headers"].as_object().into_iter().flatten() {
        head.push_str(&format!(
            "{name}: {}\r\n",
            value.as_str().unwrap_or_default()
        ));
    }
    let body = match &request["body"] {
        Value::Null if request.get(MULTIPART_KEY).is_some_and(Value::is_array) => {
            let parts = request[MULTIPART_KEY]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            let (content_type, body) = multipart_body(parts);
            head.push_str(&format!("content-type: {content_type}\r\n"));
            body
        }
        Value::Null => Vec::new(),
        body => {
            head.push_str("content-type: application/json\r\n");
            serde_json::to_vec(body).expect("serialize request body")
        }
    };
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));

    let exchange = async {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        close_read_client(&stream)?;
        Ok::<Vec<u8>, std::io::Error>(raw)
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .map_err(|_| shape("the leg did not answer in time"))?
        .map_err(DifferentialError::Io)
}

#[cfg(test)]
fn parse_response(raw: &[u8]) -> Result<(u16, Map<String, Value>, Value), DifferentialError> {
    parse_response_for_case(raw, false)
}

/// Parse one raw answer into `(status, headers, body)`: the allowlisted headers, and for a case
/// whose `cors_headers` key is true also every `access-control-` header after them, by name
/// (Python `http_corpus.normalize_response`).
pub(super) fn parse_response_for_case(
    raw: &[u8],
    cors_headers: bool,
) -> Result<(u16, Map<String, Value>, Value), DifferentialError> {
    let (head, body) = answer_parts(raw)?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| shape("the response has no status code"))?;
    // A repeated header is one field whose values join with ", ", as httpx reports it.
    let header = |wanted: &str| {
        let values: Vec<&str> = head
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case(wanted)
                    .then(|| value.trim())
            })
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    };
    let content_type = header("content-type");
    let value = if body.is_empty() {
        Value::Null
    } else if is_json(content_type.as_deref()) {
        serde_json::from_slice(&body)
            .map_err(|error| shape(format!("the body is not JSON: {error}")))?
    } else {
        Value::String(String::from_utf8_lossy(&body).into_owned())
    };
    let mut headers: Map<String, Value> = RESPONSE_HEADER_ALLOWLIST
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), Value::String(header(name)?))))
        .collect();
    if cors_headers {
        let names: BTreeSet<String> = head
            .lines()
            .skip(1)
            .filter_map(|line| Some(line.split_once(':')?.0.trim().to_ascii_lowercase()))
            .filter(|name| name.starts_with(CORS_HEADER_PREFIX))
            .collect();
        for name in names {
            if let Some(value) = header(&name) {
                headers.insert(name, Value::String(value));
            }
        }
    }
    Ok((status, headers, value))
}

/// Split one raw answer into its head (status line and header lines) and its body bytes, with a
/// `chunked` body decoded.
pub(super) fn answer_parts(raw: &[u8]) -> Result<(&str, Vec<u8>), DifferentialError> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| shape("the response has no header end"))?;
    let head =
        std::str::from_utf8(&raw[..split]).map_err(|_| shape("the response head is not UTF-8"))?;
    // A repeated header is one field whose values join with ", ", as httpx reports it.
    let coding: Vec<&str> = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("transfer-encoding")
                .then(|| value.trim())
        })
        .collect();
    let chunked = coding.join(", ").eq_ignore_ascii_case("chunked");
    let raw_body = &raw[split + 4..];
    let body = if chunked {
        dechunk(raw_body)?
    } else {
        raw_body.to_vec()
    };
    Ok((head, body))
}

/// Decode a `chunked` transfer-coding body.
fn dechunk(mut body: &[u8]) -> Result<Vec<u8>, DifferentialError> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| shape("a chunk size line is unterminated"))?;
        let size_text = std::str::from_utf8(&body[..line_end])
            .map_err(|_| shape("a chunk size is not UTF-8"))?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| shape("a chunk size is not hex"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err(shape("a chunk is truncated"));
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::super::backend::{PROBE, stub_target};
    use super::*;
    use crate::common::refused_addr;
    use gobby_daemon::front_door::routes::FAMILIES;
    use gobby_test_support::corpus_v2::{CORPUS_DIR, read_json};
    use serde_json::{Map, json};
    use time::format_description::well_known::Rfc3339;
    use time::{Duration, OffsetDateTime};

    fn at(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("rfc3339 test timestamp")
    }

    /// A window that covers every timestamp these tests use.
    fn wide_window() -> Window {
        Window {
            start: OffsetDateTime::UNIX_EPOCH,
            end: OffsetDateTime::UNIX_EPOCH + Duration::days(100_000),
        }
    }

    /// A one-hour window that excludes 2023-11-15.
    fn narrow_window() -> Window {
        Window {
            start: at("2023-11-14T22:00:00Z"),
            end: at("2023-11-14T23:00:00Z"),
        }
    }

    fn http_case(name: &str, family: &str, backend: &str, path: &str) -> Case {
        Case {
            name: name.to_owned(),
            schema_version: 3,
            kind: Kind::Http,
            family: family.to_owned(),
            target: "front_door".to_owned(),
            backend: backend.to_owned(),
            ledger_key: Some(format!("HTTP GET {path}")),
            request: Some(
                json!({"method": "GET", "path": path, "query": {}, "headers": {}, "body": null}),
            ),
            invocation: None,
            cli_seed: Vec::new(),
            response: None,
            db_delta: Vec::new(),
            side_effects: Vec::new(),
            cors_headers: false,
            platform_http: false,
            normalizers: Map::new(),
            mask: json!([]),
            waiver: None,
            native_response: None,
            b64json_answers: Vec::new(),
        }
    }

    /// A schema 2 file of the v2 corpus, read as it is.
    fn v2_case(file: &str) -> Case {
        let document = read_json(&Path::new(CORPUS_DIR).join(file));
        Case {
            name: document["name"].as_str().expect("name").to_owned(),
            schema_version: 2,
            kind: Kind::Http,
            family: document["family"].as_str().expect("family").to_owned(),
            target: "front_door".to_owned(),
            backend: document["backend"].as_str().expect("backend").to_owned(),
            ledger_key: None,
            request: Some(document["request"].clone()),
            invocation: None,
            cli_seed: Vec::new(),
            response: Some(document["response"].clone()),
            db_delta: Vec::new(),
            side_effects: Vec::new(),
            cors_headers: false,
            platform_http: false,
            normalizers: Map::new(),
            mask: document["mask"].clone(),
            waiver: None,
            native_response: None,
            b64json_answers: Vec::new(),
        }
    }

    fn observation(response: Value) -> Observation {
        Observation {
            response,
            db_delta: Vec::new(),
            side_effects: Vec::new(),
        }
    }

    fn verdict_lines(home: &Path) -> Vec<Value> {
        std::fs::read_to_string(home.join(DIFFERENTIAL_FILE))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("verdict line"))
            .collect()
    }

    #[test]
    fn equal_legs_with_no_deltas_match() {
        let case = http_case("equal", "probe", "up", "/probe/native");
        let leg = observation(json!({"status": 200, "body": "same"}));
        assert_eq!(
            compare_legs(&case, &wide_window(), &leg, &leg).expect("compares"),
            Verdict::Match
        );
    }

    #[test]
    fn a_db_delta_difference_is_a_diff_at_its_recorded_pointer() {
        let case = http_case("db", "probe", "up", "/probe/native");
        let proxy = Observation {
            response: json!({"status": 200, "body": "same"}),
            db_delta: vec![json!({
                "added": [],
                "removed": [],
                "changed": [{"key": {"id": 1}, "column": "revision", "before": 1, "after": 2}]
            })],
            side_effects: Vec::new(),
        };
        let mut native = proxy.clone();
        native.db_delta[0]["changed"][0]["after"] = json!(3);
        assert_eq!(
            compare_legs(&case, &wide_window(), &proxy, &native).expect("compares"),
            Verdict::Diff {
                pointer: "/db_delta/0/recorded/changed/0/after".to_owned()
            }
        );
    }

    #[test]
    fn a_side_effect_difference_is_a_diff_at_its_recorded_pointer() {
        let case = http_case("effects", "probe", "up", "/probe/native");
        let proxy = Observation {
            response: json!({"status": 200, "body": "same"}),
            db_delta: Vec::new(),
            side_effects: vec![json!([{"change": "created", "path": "a.json"}])],
        };
        let mut native = proxy.clone();
        native.side_effects = vec![json!([{"change": "created", "path": "b.json"}])];
        assert_eq!(
            compare_legs(&case, &wide_window(), &proxy, &native).expect("compares"),
            Verdict::Diff {
                pointer: "/side_effects/0/recorded/0/path".to_owned()
            }
        );
    }

    #[test]
    fn a_timestamp_outside_the_window_is_an_error_not_a_verdict() {
        let mut case = http_case("timestamp", "probe", "up", "/probe/native");
        case.normalizers
            .insert("/response/body/at".to_owned(), json!("timestamp"));
        let leg = observation(json!({"status": 200, "body": {"at": "2023-11-15T00:00:00Z"}}));
        let error = compare_legs(&case, &narrow_window(), &leg, &leg).expect_err("outside");
        assert!(
            matches!(
                error,
                DifferentialError::Normalize(NormalizeError::OutsideWindow { .. })
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_native_response_mismatch_is_a_diff_at_the_response_pointer() {
        let (target, _seen) = stub_target().await;
        let home = tempfile::tempdir().expect("home");
        let case = http_case("probe_native", "probe", "up", "/probe/native");
        let verdict = run_differential(
            &case,
            &[&PROBE],
            target,
            home.path(),
            &wide_window(),
            Extras::default(),
            Extras::default(),
        )
        .await
        .expect("runs");
        assert_eq!(
            verdict,
            Verdict::Diff {
                pointer: "/response/body".to_owned()
            }
        );
        assert_eq!(
            verdict_lines(home.path()),
            vec![json!({
                "case": "probe_native",
                "family": "probe",
                "outcome": "diff",
                "pointer": "/response/body"
            })]
        );
    }

    #[tokio::test]
    async fn health_native_leg_falls_through_when_the_backend_is_up() {
        let case = v2_case("health_ok.json");
        let recorded = case.response.clone().expect("recorded response");
        let recorded_target = recorded_target_task(&recorded).await;
        let target = recorded_target.addr;
        let home = tempfile::tempdir().expect("home");
        let proxy = run_leg(
            &case,
            FAMILIES,
            RouteBackend::Proxy,
            target,
            home.path(),
            Extras::default(),
        )
        .await
        .expect("proxy leg");
        assert_eq!(
            proxy.response["status"], recorded["status"],
            "the proxy leg answers the recorded status"
        );
        let verdict = run_differential(
            &case,
            FAMILIES,
            target,
            home.path(),
            &wide_window(),
            Extras::default(),
            Extras::default(),
        )
        .await
        .expect("runs");
        // Open item: the health family's native leg is `proxy::forward` to the proxy
        // target, so this is a fall-through, not native parity.
        assert_eq!(verdict, Verdict::NativeFallthrough);
        assert_eq!(
            verdict_lines(home.path())[0]["outcome"],
            "native-fallthrough"
        );
        recorded_target
            .stop()
            .await
            .expect("the recorded target closes its connections");
    }

    #[tokio::test]
    async fn a_serve_error_in_the_recorded_target_fails_its_leg() {
        let listener = bind_loopback(0).await.expect("bind the target");
        let target = spawn_target(listener, |stream| async move {
            drop(stream);
            Err(std::io::Error::other("injected serve error"))
        });
        let mut stream = TcpStream::connect(target.addr).await.expect("connect");
        let mut raw = Vec::new();
        // The end of stream shows the connection was accepted and served.
        tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut raw))
            .await
            .expect("the target closes in time")
            .expect("read to the end");
        let error = Leg(Vec::new())
            .stop(Some(target))
            .await
            .expect_err("a serve error fails the leg");
        assert_eq!(error.to_string(), "injected serve error");
    }

    #[tokio::test]
    async fn an_accept_error_in_the_recorded_target_fails_its_leg() {
        let target = spawn_target(
            FailingAccept(Some(std::io::Error::other("injected accept error"))),
            |_stream| async { Ok(()) },
        );
        // The accept task ends once its accept has failed; stop must still report why.
        target.accept_ended().await;
        let error = Leg(Vec::new())
            .stop(Some(target))
            .await
            .expect_err("an accept error fails the leg");
        assert_eq!(error.to_string(), "injected accept error");
    }

    #[tokio::test]
    async fn health_native_leg_falls_through_when_the_backend_is_down() {
        let case = v2_case("health_backend_down.json");
        let recorded = case.response.clone().expect("recorded response");
        let target = refused_addr().await;
        let home = tempfile::tempdir().expect("home");
        let proxy = run_leg(
            &case,
            FAMILIES,
            RouteBackend::Proxy,
            target,
            home.path(),
            Extras::default(),
        )
        .await
        .expect("proxy leg");
        assert_eq!(
            proxy.response["status"], recorded["status"],
            "the proxy leg answers the recorded status"
        );
        let verdict = run_differential(
            &case,
            FAMILIES,
            target,
            home.path(),
            &wide_window(),
            Extras::default(),
            Extras::default(),
        )
        .await
        .expect("runs");
        // Open item: the native health leg falls through to the proxy target, so the
        // backend-down case is a fall-through too.
        assert_eq!(verdict, Verdict::NativeFallthrough);
    }

    #[tokio::test]
    async fn a_path_without_a_native_handler_is_a_fall_through_never_a_match() {
        let (target, seen) = stub_target().await;
        let home = tempfile::tempdir().expect("home");
        let case = http_case("probe_shared", "probe", "up", "/probe/shared");
        let verdict = run_differential(
            &case,
            &[&PROBE],
            target,
            home.path(),
            &wide_window(),
            Extras::default(),
            Extras::default(),
        )
        .await
        .expect("runs");
        assert_eq!(verdict, Verdict::NativeFallthrough);
        assert_eq!(
            seen.lock().expect("seen").len(),
            1,
            "only the proxied leg reaches the proxy target; the native leg reaches the tripwire"
        );
        assert_eq!(
            verdict_lines(home.path())[0]["outcome"],
            "native-fallthrough"
        );
    }

    #[tokio::test]
    async fn a_family_without_a_native_backend_runs_no_leg() {
        let (target, seen) = stub_target().await;
        let home = tempfile::tempdir().expect("home");
        let case = http_case("unknown", "missing-family", "up", "/api/missing-family/x");
        let verdict = run_differential(
            &case,
            FAMILIES,
            target,
            home.path(),
            &wide_window(),
            Extras::default(),
            Extras::default(),
        )
        .await
        .expect("runs");
        assert_eq!(verdict, Verdict::NoNativeBackend);
        assert_eq!(verdict.outcome(), "no-native-backend");
        assert!(
            seen.lock().expect("seen").is_empty(),
            "no leg reaches the stub"
        );
        assert_eq!(
            verdict_lines(home.path())[0]["outcome"],
            "no-native-backend"
        );
    }

    #[test]
    fn a_verdict_line_names_the_case_family_outcome_and_pointer() {
        let case = http_case("line", "probe", "up", "/probe/native");
        assert_eq!(
            record_line(&case, &Verdict::Match),
            json!({"case": "line", "family": "probe", "outcome": "match", "pointer": null})
        );
    }

    #[test]
    fn a_duplicated_allowlisted_header_joins_its_values_as_httpx_does() {
        // Golden (Python http_corpus.normalize_response over httpx): retry-after 1 and 2 join as
        // "1, 2"; date is not on the allowlist and is absent.
        let raw = b"HTTP/1.1 200 OK\r\nRetry-After: 1\r\nretry-after: 2\r\ncontent-type: application/json\r\nDate: Tue, 01 Mar 2026 12:00:00 GMT\r\ncontent-length: 2\r\n\r\n{}";
        let (status, headers, body) = parse_response(raw).expect("the response parses");
        assert_eq!(status, 200);
        assert_eq!(headers["retry-after"], json!("1, 2"));
        assert!(!headers.contains_key("date"));
        assert_eq!(body, json!({}));
    }

    #[test]
    fn a_header_only_difference_between_the_legs_is_a_diff_at_the_header() {
        // Golden (Python _first_difference): /response/headers/retry-after.
        let case = http_case("hdr", "health", "up", "/api/health");
        let proxy =
            observation(json!({"status": 200, "headers": {"retry-after": "1"}, "body": null}));
        let native =
            observation(json!({"status": 200, "headers": {"retry-after": "2"}, "body": null}));
        let verdict =
            compare_legs(&case, &wide_window(), &proxy, &native).expect("the legs compare");
        assert_eq!(
            verdict,
            Verdict::Diff {
                pointer: "/response/headers/retry-after".to_owned()
            }
        );
    }

    #[test]
    fn a_missing_allowlisted_header_is_a_diff_at_its_header() {
        // Golden (Python _first_difference): /response/headers/cache-control.
        let case = http_case("hdr", "health", "up", "/api/health");
        let proxy = observation(
            json!({"status": 200, "headers": {"cache-control": "no-store"}, "body": null}),
        );
        let native = observation(json!({"status": 200, "headers": {}, "body": null}));
        let verdict =
            compare_legs(&case, &wide_window(), &proxy, &native).expect("the legs compare");
        assert_eq!(
            verdict,
            Verdict::Diff {
                pointer: "/response/headers/cache-control".to_owned()
            }
        );
    }
}
