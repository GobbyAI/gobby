//! Claude stream-json reading, control correlation and inbound control answers,
//! ported from SDK 0.2.144 `query.py:297-643` and `subprocess_cli.py:191-213,1081-1142`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::super::launch::ProtocolChild;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use super::super::ClientError;
use super::super::diagnostics::{redact, redact_json};
use super::super::transport::Writer;
use super::{ClaudeControlCallback, ClaudeControlRequest, ClaudeEvent};

/// `_send_control_request`'s default `timeout` (`query.py:599`).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) type EventSender = mpsc::UnboundedSender<Result<ClaudeEvent, ClientError>>;
type Waiter = oneshot::Sender<Result<Value, ClientError>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Newline framing bounded per message, counted in decoded characters as the SDK's
/// `guard` counts `len(line)` and the pending partial line (`:1090-1107`).
pub(super) struct FrameReader<R> {
    inner: BufReader<R>,
    line: Vec<u8>,
    chars: usize,
    limit: usize,
}

pub(super) struct Line {
    bytes: Vec<u8>,
    complete: bool,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub(super) fn new(reader: R, limit: usize) -> Self {
        Self {
            inner: BufReader::new(reader),
            line: Vec::new(),
            chars: 0,
            limit,
        }
    }

    async fn read_line(&mut self) -> io::Result<Option<Line>> {
        loop {
            let buffer = self.inner.fill_buf().await?;
            if buffer.is_empty() {
                self.chars = 0;
                return Ok((!self.line.is_empty()).then(|| Line {
                    bytes: std::mem::take(&mut self.line),
                    complete: false,
                }));
            }
            let newline = buffer.iter().position(|&byte| byte == b'\n');
            let chunk = &buffer[..newline.unwrap_or(buffer.len())];
            self.chars += chunk.iter().filter(|&&byte| byte & 0xC0 != 0x80).count();
            self.line.extend_from_slice(chunk);
            let consumed = newline.map_or(chunk.len(), |at| at + 1);
            self.inner.consume(consumed);
            if self.chars > self.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "JSON message exceeded maximum buffer size of {} bytes",
                        self.limit
                    ),
                ));
            }
            if newline.is_some() {
                self.chars = 0;
                return Ok(Some(Line {
                    bytes: std::mem::take(&mut self.line),
                    complete: true,
                }));
            }
        }
    }
}

/// Why the reader stopped; each pending waiter and the event stream get one copy.
enum Failure {
    Decode(String),
    Read(String),
    Exit(String),
}

impl Failure {
    fn error(&self) -> ClientError {
        match self {
            Self::Decode(text) => {
                ClientError::Io(io::Error::new(io::ErrorKind::InvalidData, text.clone()))
            }
            Self::Read(text) => ClientError::Io(io::Error::other(text.clone())),
            Self::Exit(text) => ClientError::UnexpectedEof(text.clone()),
        }
    }
}

/// `CLIJSONDecodeError` text: the first 100 characters of the redacted line.
fn decode_failure(line: &str, credentials: &[String]) -> Failure {
    let excerpt: String = redact(line, credentials).chars().take(100).collect();
    Failure::Decode(format!("Failed to decode JSON: {excerpt}..."))
}

/// `_parse_stdout_line`: blank and non-`{` lines carry no message; a `{` line that
/// does not parse is fatal.
fn parse_line(bytes: &[u8], credentials: &[String]) -> Result<Option<Value>, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|error| Failure::Read(error.to_string()))?;
    let line = text.trim();
    if line.is_empty() {
        return Ok(None);
    }
    if !line.starts_with('{') {
        tracing::debug!(bytes = line.len(), "Skipping non-JSON Claude stdout line");
        return Ok(None);
    }
    serde_json::from_str(line)
        .map(Some)
        .map_err(|_| decode_failure(line, credentials))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `_error_result_text` (`query.py:55-80`).
fn error_result_text(result: &Value) -> String {
    let errors: Vec<&str> = match result.get("errors") {
        Some(Value::String(text)) => vec![text.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let errors: Vec<&str> = errors
        .into_iter()
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .collect();
    if !errors.is_empty() {
        return errors.join("; ");
    }
    if let Some(text) = result.get("result").and_then(Value::as_str).map(str::trim)
        && !text.is_empty()
    {
        return text.to_owned();
    }
    if let Some(subtype) = result.get("subtype").and_then(Value::as_str)
        && !subtype.is_empty()
        && subtype != "success"
    {
        return subtype.to_owned();
    }
    match result.get("api_error_status") {
        Some(Value::Null) | None => "unknown error".into(),
        Some(status) => format!("API error (HTTP {})", python_str(status)),
    }
}

/// Python `str()` of a JSON value for the messages the SDK formats with f-strings.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn event(message: Value) -> ClaudeEvent {
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match kind.as_str() {
        "system" => ClaudeEvent::System(message),
        "assistant" => ClaudeEvent::Assistant(message),
        "user" => ClaudeEvent::User(message),
        "stream_event" => ClaudeEvent::Partial(message),
        "result" => ClaudeEvent::Result(message),
        _ => ClaudeEvent::Provider {
            kind,
            data: message,
        },
    }
}

/// Correlation state shared by the client, the reader and control handlers.
pub(super) struct Shared {
    pub(super) writer: Writer,
    /// `None` once retired: new requests fail at once instead of waiting forever.
    pending: Mutex<Option<HashMap<String, Waiter>>>,
    handlers: Mutex<HashMap<String, AbortHandle>>,
    counter: AtomicU64,
    control: Option<ClaudeControlCallback>,
    hook_ids: HashSet<String>,
    sdk_servers: HashSet<String>,
    credentials: Vec<String>,
}

impl Shared {
    pub(super) fn new(
        writer: Writer,
        control: Option<ClaudeControlCallback>,
        hooks: Option<&Value>,
        mcp_servers: Option<&Value>,
        credentials: Vec<String>,
    ) -> Self {
        // The CLI calls back only with ids from the initialize `hooks` registration.
        let hook_ids = hooks
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|events| events.values())
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(|matcher| matcher.get("hookCallbackIds")?.as_array())
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        // Only `type: "sdk"` servers are answered in process (`query.py:657`).
        let sdk_servers = mcp_servers
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, config)| config.get("type").and_then(Value::as_str) == Some("sdk"))
            .map(|(name, _)| name.clone())
            .collect();
        Self {
            writer,
            pending: Mutex::new(Some(HashMap::new())),
            handlers: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            control,
            hook_ids,
            sdk_servers,
            credentials,
        }
    }

    /// `_send_control_request` (`query.py:598-643`). A reply, the reader, `disconnect`
    /// or the SDK deadline ends every wait; a failed wait leaves no waiter behind.
    pub(super) async fn request(
        &self,
        request: Value,
        initialize_override: Option<&OsStr>,
    ) -> Result<Value, ClientError> {
        let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
        if subtype == "initialize" {
            // `client.py:166` parses the setting before anything is sent.
            initialize_deadline(initialize_override)?;
        }
        let counter = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let random = uuid::Uuid::new_v4().simple().to_string();
        let request_id = format!("req_{counter}_{}", &random[..8]);
        let (sender, receiver) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(pending) => pending.insert(request_id.clone(), sender),
            None => return Err(closed()),
        };
        // `query.py:640-642`: a request that stops waiting, by error, timeout or a
        // dropped future, stops listening for its reply.
        let _registered = Registered {
            shared: self,
            request_id: &request_id,
        };
        let frame =
            json!({"type": "control_request", "request_id": request_id, "request": request});
        self.writer
            .write_message(&frame)
            .await
            .map_err(ClientError::Io)?;
        let response = await_control_response(
            async { receiver.await.unwrap_or_else(|_| Err(closed())) },
            subtype,
            initialize_override,
        )
        .await?;
        Ok(match response {
            Value::Object(_) => response,
            _ => json!({}),
        })
    }

    pub(super) fn retire(&self, error: impl Fn() -> ClientError) {
        let waiters = lock(&self.pending).take();
        for (_, waiter) in waiters.into_iter().flatten() {
            let _ = waiter.send(Err(error()));
        }
    }

    pub(super) fn abort_handlers(&self) {
        for (_, handler) in lock(&self.handlers).drain() {
            handler.abort();
        }
    }

    fn resolve(&self, response: &Value) {
        let Some(request_id) = response.get("request_id").and_then(Value::as_str) else {
            return;
        };
        let Some(waiter) = lock(&self.pending)
            .as_mut()
            .and_then(|pending| pending.remove(request_id))
        else {
            return;
        };
        let result = if response.get("subtype").and_then(Value::as_str) == Some("error") {
            let error = match response.get("error") {
                None => "Unknown error".to_owned(),
                // Redacted before formatting, which escapes quotes and backslashes.
                Some(error) => python_str(&redact_json(error, &self.credentials)),
            };
            Err(ClientError::Refused(redact(&error, &self.credentials)))
        } else {
            Ok(response
                .get("response")
                .cloned()
                .unwrap_or_else(|| json!({})))
        };
        let _ = waiter.send(result);
    }

    fn spawn_handler(self: &Arc<Self>, request_id: Value, request: Value) {
        let key = handler_key(&request_id);
        let mut handlers = lock(&self.handlers);
        let shared = self.clone();
        let owned_key = key.clone();
        let task = tokio::spawn(async move {
            shared.answer(request_id, &request).await;
            lock(&shared.handlers).remove(&owned_key);
        });
        handlers.insert(key, task.abort_handle());
    }

    fn cancel_handler(&self, request_id: &Value) {
        if let Some(handler) = lock(&self.handlers).remove(&handler_key(request_id)) {
            handler.abort();
        }
    }

    /// `_handle_control_request` (`query.py:469-596`); a closed pipe drops the reply.
    async fn answer(&self, request_id: Value, request: &Value) {
        let response = match self.dispatch(request).await {
            Ok(data) => json!({"subtype": "success", "request_id": request_id, "response": data}),
            Err(error) => json!({"subtype": "error", "request_id": request_id, "error": error}),
        };
        let reply = json!({"type": "control_response", "response": response});
        if self.writer.write_message(&reply).await.is_err() {
            tracing::debug!("Claude control reply dropped: provider stdin closed");
        }
    }

    async fn dispatch(&self, request: &Value) -> Result<Value, String> {
        let subtype = request.get("subtype");
        match subtype.and_then(Value::as_str) {
            Some("can_use_tool") => {
                let control = self
                    .control
                    .as_ref()
                    .ok_or("canUseTool callback is not provided")?;
                control(ClaudeControlRequest::Permission(request.clone()))
                    .await
                    .map_err(|error| error.0)
            }
            Some("hook_callback") => {
                let callback_id = request.get("callback_id");
                match (&self.control, callback_id.and_then(Value::as_str)) {
                    (Some(control), Some(id)) if self.hook_ids.contains(id) => {
                        control(ClaudeControlRequest::Hook(request.clone()))
                            .await
                            .map_err(|error| error.0)
                    }
                    _ => Err(format!(
                        "No hook callback found for ID: {}",
                        callback_id.map_or_else(|| "None".into(), python_str)
                    )),
                }
            }
            Some("mcp_message") => {
                let server = request
                    .get("server_name")
                    .and_then(Value::as_str)
                    .filter(|server| !server.is_empty());
                let message = request
                    .get("message")
                    .filter(|message| message.as_object().is_some_and(|fields| !fields.is_empty()));
                let (Some(server), Some(message)) = (server, message) else {
                    return Err("Missing server_name or message for MCP request".into());
                };
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                let response = match &self.control {
                    Some(control) if self.sdk_servers.contains(server) => {
                        match control(ClaudeControlRequest::Mcp(request.clone())).await {
                            Ok(Value::Null) => json!({"jsonrpc": "2.0", "result": {}}),
                            Ok(response) => response,
                            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": {
                                "code": -32603,
                                "message": if error.0.is_empty() { "CallbackError".into() } else { error.0 },
                            }}),
                        }
                    }
                    _ => json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32601,
                        "message": format!("Server '{server}' not found"),
                    }}),
                };
                Ok(json!({"mcp_response": response}))
            }
            _ => Err(format!(
                "Unsupported control request subtype: {}",
                subtype.map_or_else(|| "None".into(), python_str)
            )),
        }
    }
}

/// Removes an outgoing request's waiter however its wait ends; after a reply the
/// reader has already removed it.
struct Registered<'a> {
    shared: &'a Shared,
    request_id: &'a str,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        if let Some(pending) = lock(&self.shared.pending).as_mut() {
            pending.remove(self.request_id);
        }
    }
}

fn handler_key(request_id: &Value) -> String {
    request_id
        .as_str()
        .map_or_else(|| request_id.to_string(), str::to_owned)
}

/// The SDK's control deadline (`query.py:599,628-643`). Initialize waits
/// `max(CLAUDE_CODE_STREAM_CLOSE_TIMEOUT ms / 1000, 60)` s (`client.py:164-169`).
pub(super) async fn await_control_response(
    reply: impl Future<Output = Result<Value, ClientError>>,
    subtype: &str,
    initialize_override: Option<&OsStr>,
) -> Result<Value, ClientError> {
    let deadline = if subtype == "initialize" {
        initialize_deadline(initialize_override)?
    } else {
        Some(CONTROL_TIMEOUT)
    };
    let Some(deadline) = deadline else {
        return reply.await;
    };
    tokio::time::timeout(deadline, reply)
        .await
        .unwrap_or_else(|_| {
            Err(ClientError::Timeout(format!(
                "Control request timeout: {subtype}"
            )))
        })
}

/// `None` only when the finite configured deadline is too large to represent.
fn initialize_deadline(value: Option<&OsStr>) -> Result<Option<Duration>, ClientError> {
    let Some(value) = value else {
        return Ok(Some(CONTROL_TIMEOUT));
    };
    let digits = python_int(&value.to_string_lossy()).ok_or_else(|| {
        ClientError::Launch("CLAUDE_CODE_STREAM_CLOSE_TIMEOUT is not an integer".into())
    })?;
    // `int / 1000.0` converts the int with correct rounding, raising `OverflowError`
    // when it rounds past the largest float.
    let millis: f64 = digits.parse().unwrap_or(f64::INFINITY);
    if !millis.is_finite() {
        return Err(ClientError::Launch(
            "CLAUDE_CODE_STREAM_CLOSE_TIMEOUT: int too large to convert to float".into(),
        ));
    }
    let seconds = (millis / 1000.0).max(CONTROL_TIMEOUT.as_secs_f64());
    Ok(Duration::try_from_secs_f64(seconds).ok())
}

/// Python `int(text)` in base 10, returned as ASCII digits with an optional `-`:
/// Unicode `White_Space` around an optional sign, Unicode decimal digits, and
/// single underscores between digits.
fn python_int(text: &str) -> Option<String> {
    let text = text.trim();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.strip_prefix('+').unwrap_or(text)),
    };
    let mut ascii = String::from(sign);
    for group in digits.split('_') {
        if group.is_empty() {
            return None;
        }
        for digit in group.chars() {
            ascii.push(char::from(b'0' + decimal_value(digit)?));
        }
    }
    Some(ascii)
}

/// `unicodedata.decimal`: every Unicode decimal digit sits in a run of ten that
/// starts at one of these zeros (Unicode 16.0, the pinned CPython 3.14 database).
fn decimal_value(character: char) -> Option<u8> {
    const ZEROS: [u32; 76] = [
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
        0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x10d40, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450,
        0x114d0, 0x11650, 0x116c0, 0x116d0, 0x116da, 0x11730, 0x118e0, 0x11950, 0x11bf0, 0x11c50,
        0x11d50, 0x11da0, 0x11f50, 0x16130, 0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce,
        0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
    ];
    let code = u32::from(character);
    let zero = ZEROS[ZEROS.partition_point(|&zero| zero <= code).checked_sub(1)?];
    u8::try_from(code - zero).ok().filter(|value| *value < 10)
}

fn closed() -> ClientError {
    ClientError::UnexpectedEof("Claude client disconnected".into())
}

/// `_read_messages` (`query.py:308-467`) over `_read_messages_impl`. On a fatal
/// error or a failed exit, every waiter and the event stream receive the error. A
/// clean EOF retires waiters too, since no request deadline would otherwise end them.
pub(super) async fn run<R: AsyncRead + Unpin>(
    shared: Arc<Shared>,
    mut frames: FrameReader<R>,
    child: Arc<tokio::sync::Mutex<ProtocolChild>>,
    events: EventSender,
) {
    let mut last_error_result: Option<Value> = None;
    let failure = loop {
        let line = match frames.read_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break None,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                break Some(decode_failure(&error.to_string(), &shared.credentials));
            }
            Err(error) => break Some(Failure::Read(error.to_string())),
        };
        let message = match parse_line(&line.bytes, &shared.credentials) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(failure) if line.complete => break Some(failure),
            Err(_) => {
                tracing::debug!("Dropping truncated JSON at end of Claude stdout");
                continue;
            }
        };
        let kind = message.get("type").and_then(Value::as_str);
        match kind {
            Some("control_response") => {
                shared.resolve(message.get("response").unwrap_or(&Value::Null));
                continue;
            }
            Some("control_request") => {
                let Some(request_id) = message.get("request_id") else {
                    break Some(Failure::Read(
                        "Claude control request without request_id".into(),
                    ));
                };
                let request = message.get("request").cloned().unwrap_or(Value::Null);
                shared.spawn_handler(request_id.clone(), request);
                continue;
            }
            Some("control_cancel_request") => {
                if let Some(request_id) = message.get("request_id").filter(|id| truthy(id)) {
                    shared.cancel_handler(request_id);
                }
                continue;
            }
            Some("transcript_mirror") => continue,
            Some("result") => {
                last_error_result = message
                    .get("is_error")
                    .is_some_and(truthy)
                    .then(|| message.clone());
            }
            Some("system")
                if message.get("subtype").and_then(Value::as_str)
                    == Some("session_state_changed") => {}
            _ => last_error_result = None,
        }
        let _ = events.send(Ok(event(message)));
    };
    let failure = match failure {
        Some(failure) => Some(failure),
        None => exit_failure(&child, last_error_result.as_ref(), &shared.credentials).await,
    };
    match failure {
        Some(failure) => {
            shared.retire(|| failure.error());
            let _ = events.send(Err(failure.error()));
        }
        None => shared.retire(|| ClientError::UnexpectedEof("Claude CLI closed its output".into())),
    }
}

/// `ProcessError`, or the `ResultError` that replaces it after an error result
/// (`subprocess_cli.py:1129-1142`, `query.py:405-431`).
async fn exit_failure(
    child: &tokio::sync::Mutex<ProtocolChild>,
    last_error_result: Option<&Value>,
    credentials: &[String],
) -> Option<Failure> {
    let code = match child.lock().await.wait().await {
        Ok(status) => exit_code(status),
        Err(_) => -1,
    };
    if code == 0 {
        return None;
    }
    Some(Failure::Exit(match last_error_result {
        Some(result) => redact(
            &format!(
                "Claude Code returned an error result: {} (exit code: {code})",
                error_result_text(&redact_json(result, credentials))
            ),
            credentials,
        ),
        None => format!(
            "Command failed with exit code {code} (exit code: {code})\nError output: Check stderr output for details"
        ),
    }))
}

/// asyncio's `returncode`: the exit status, or the negated signal number.
fn exit_code(status: std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -i64::from(signal);
        }
    }
    status.code().map_or(-1, i64::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_deadline_follows_python_int_parsing() {
        let deadline = |text: &str| initialize_deadline(Some(OsStr::new(text)));
        assert_eq!(deadline(" 90_000 ").unwrap(), Some(Duration::from_secs(90)));
        assert_eq!(deadline("-5").unwrap(), Some(CONTROL_TIMEOUT));
        // `٧٢٥٠٠` (Arabic-Indic) and mathematical digits, with Unicode whitespace.
        assert_eq!(
            deadline("\u{a0}\u{667}\u{662}\u{665}\u{660}\u{660}\u{3000}").unwrap(),
            Some(Duration::from_millis(72_500))
        );
        assert_eq!(
            deadline("\u{1d7d7}\u{1d7d8}_\u{1d7ce}\u{1d7ce}\u{1d7ce}").unwrap(),
            Some(Duration::from_secs(90))
        );
        // A finite float too large for a `Duration` waits without a deadline.
        assert_eq!(deadline(&format!("1{}", "0".repeat(300))).unwrap(), None);
        for overflow in ["9".repeat(400), format!("-{}", "9".repeat(400))] {
            assert!(matches!(deadline(&overflow), Err(ClientError::Launch(text))
                    if text.ends_with("int too large to convert to float")),);
        }
        for invalid in [
            "", "1.5", "_1", "1__0", "ten", "\u{b2}", "\u{2160}", "- 5", "+-5", "\u{1c}5",
        ] {
            assert!(
                matches!(deadline(invalid), Err(ClientError::Launch(_))),
                "{invalid}"
            );
        }
    }

    fn pending_ids(shared: &Shared) -> Vec<String> {
        lock(&shared.pending)
            .as_ref()
            .map(|pending| pending.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// A caller that drops its request future stops listening at once, and a
    /// reply that arrives afterwards cannot reach a later request.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_control_request_leaves_no_waiter() {
        let mut child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let shared = Shared::new(Writer::new(stdin), None, None, None, Vec::new());
        let mut abandoned = Box::pin(shared.request(json!({"subtype": "interrupt"}), None));
        let poll = std::future::poll_fn(|context| {
            std::task::Poll::Ready(abandoned.as_mut().poll(context).is_pending())
        });
        assert!(poll.await);
        let [abandoned_id] = pending_ids(&shared).try_into().unwrap();
        drop(abandoned);
        assert_eq!(pending_ids(&shared), Vec::<String>::new());

        let mut later = Box::pin(shared.request(json!({"subtype": "interrupt"}), None));
        let poll = std::future::poll_fn(|context| {
            std::task::Poll::Ready(later.as_mut().poll(context).is_pending())
        });
        assert!(poll.await);
        let [later_id] = pending_ids(&shared).try_into().unwrap();
        assert_ne!(later_id, abandoned_id);
        shared.resolve(&json!({"subtype": "error", "request_id": abandoned_id, "error": "late"}));
        assert_eq!(pending_ids(&shared), std::slice::from_ref(&later_id));
        shared
            .resolve(&json!({"subtype": "success", "request_id": later_id, "response": {"ok": 1}}));
        assert_eq!(later.await.unwrap(), json!({"ok": 1}));
        assert_eq!(pending_ids(&shared), Vec::<String>::new());
    }

    #[test]
    fn error_result_text_prefers_errors_then_result_then_subtype() {
        assert_eq!(
            error_result_text(&json!({"errors": [" a ", 1, "", "b"], "result": "r"})),
            "a; b"
        );
        assert_eq!(
            error_result_text(&json!({"errors": [], "result": " api ", "subtype": "success"})),
            "api"
        );
        assert_eq!(
            error_result_text(&json!({"subtype": "error_max_turns"})),
            "error_max_turns"
        );
        assert_eq!(
            error_result_text(&json!({"subtype": "success", "api_error_status": 529})),
            "API error (HTTP 529)"
        );
        assert_eq!(error_result_text(&json!({})), "unknown error");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn structured_control_error_masks_credentials_before_json_escaping() {
        let mut child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let secret = "synthetic\"control-secret";
        let shared = Shared::new(
            Writer::new(child.stdin.take().unwrap()),
            None,
            None,
            None,
            vec![secret.into()],
        );
        let (reply, received) = oneshot::channel();
        lock(&shared.pending)
            .as_mut()
            .unwrap()
            .insert("fixture".into(), reply);
        shared.resolve(&json!({
            "request_id": "fixture",
            "subtype": "error",
            "error": { (secret): [secret] }
        }));
        let error = received.await.unwrap().unwrap_err().to_string();
        child.kill().await.unwrap();
        assert!(error.contains("[REDACTED]"));
        assert!(!error.contains("control-secret"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn structured_exit_error_masks_credentials_before_json_escaping() {
        let child = tokio::process::Command::new("false").spawn().unwrap();
        let secret = "synthetic\"exit-secret".to_owned();
        let failure = exit_failure(
            &tokio::sync::Mutex::new(ProtocolChild::Direct(child)),
            Some(&json!({"api_error_status": [secret]})),
            std::slice::from_ref(&secret),
        )
        .await;
        let Some(Failure::Exit(text)) = failure else {
            panic!("exit failure");
        };
        assert_eq!(
            text,
            "Claude Code returned an error result: API error (HTTP [\"[REDACTED]\"]) (exit code: 1)"
        );
    }

    #[test]
    fn decode_failure_redacts_before_truncating() {
        let secret = "synthetic-credential-value".to_owned();
        let line = format!("{{\"token\": \"{secret}\"");
        let Failure::Decode(text) = decode_failure(&line, std::slice::from_ref(&secret)) else {
            panic!("decode failure");
        };
        assert!(!text.contains(&secret));
        assert!(text.starts_with("Failed to decode JSON: {\"token\": \"[REDACTED]\""));
    }

    #[tokio::test]
    async fn frame_limit_counts_characters_and_the_pending_tail() {
        let text = format!("{}\n", "\u{e9}".repeat(4));
        let mut frames = FrameReader::new(text.as_bytes(), 4);
        let line = frames.read_line().await.unwrap().unwrap();
        assert!(line.complete);
        let mut frames = FrameReader::new("abcde".as_bytes(), 4);
        let error = frames.read_line().await.err().unwrap();
        assert_eq!(
            error.to_string(),
            "JSON message exceeded maximum buffer size of 4 bytes"
        );
    }
}
