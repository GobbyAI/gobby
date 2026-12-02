//! JSON-RPC request loop and prompt stream (`acp_client.py:600-860`).

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::OwnedMutexGuard;

use super::content::{normalize_notification, py_str};
use super::diagnostics::{compact_stderr, diagnostic_excerpt};
use super::grok::normalize_grok_notification;
use super::session::{SessionState, extract_session_id};
use super::terminal::TerminalManager;
use super::transport::{LineReader, StderrDrain, Writer};
use super::{AcpEvent, ChildEnvironment, ClientError, PreToolCallback, requests};

const DEFAULT_PROMPT_TIMEOUT: f64 = 120.0;
const STDERR_SETTLE: Duration = Duration::from_millis(100);
const WARN_EXCERPT: usize = 200;

/// Explicit positive finite override, else a positive finite environment value,
/// else 120 s (rulings §11).
pub(crate) fn prompt_idle_timeout(explicit: Option<f64>, environment: Option<&OsStr>) -> Duration {
    let usable = |seconds: f64| (seconds.is_finite() && seconds > 0.0).then_some(seconds);
    let seconds = explicit
        .and_then(usable)
        .or_else(|| {
            environment
                .and_then(OsStr::to_str)
                .and_then(|text| text.trim().parse::<f64>().ok())
                .and_then(usable)
        })
        .unwrap_or(DEFAULT_PROMPT_TIMEOUT);
    Duration::from_secs_f64(seconds)
}

/// Send the provider cancellation, keeping the caller's interruption as the outcome
/// even when the cancellation write fails.
pub(crate) async fn cancel_preserving_interruption(
    interruption: io::Error,
    cancel: impl AsyncFnOnce() -> io::Result<()>,
) -> io::Error {
    if let Err(error) = cancel().await {
        log::debug!("ACP session/cancel failed during prompt cancellation: {error}");
    }
    interruption
}

pub(crate) fn cancel_notification(session_id: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session_id}})
}

/// Shared state of one provider connection.
pub(crate) struct Connection {
    pub(crate) writer: Writer,
    pub(crate) reader: Arc<tokio::sync::Mutex<LineReader>>,
    pub(crate) stderr: StderrDrain,
    pub(crate) state: Mutex<SessionState>,
    pub(crate) terminals: TerminalManager,
    pub(crate) pre_tool: Option<PreToolCallback>,
    ids: AtomicI64,
    pub(crate) cli_name: String,
    pub(crate) display_name: String,
    pub(crate) cwd: PathBuf,
    pub(crate) caller_roots: Vec<String>,
    pub(crate) base_env: ChildEnvironment,
    pub(crate) request_timeout: Duration,
    pub(crate) prompt_timeout: Duration,
    pub(crate) credentials: Vec<String>,
    pub(crate) active_prompt: Mutex<Option<String>>,
}

pub(crate) struct ConnectionParts {
    pub(crate) writer: Writer,
    pub(crate) reader: LineReader,
    pub(crate) stderr: StderrDrain,
    pub(crate) pre_tool: Option<PreToolCallback>,
    pub(crate) cli_name: String,
    pub(crate) display_name: String,
    pub(crate) cwd: PathBuf,
    pub(crate) caller_roots: Vec<String>,
    pub(crate) base_env: ChildEnvironment,
    pub(crate) request_timeout: Duration,
    pub(crate) prompt_timeout: Duration,
    pub(crate) credentials: Vec<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn is_request(message: &Map<String, Value>) -> bool {
    message.contains_key("id") && message.get("method").is_some_and(super::content::truthy)
}

fn seconds(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f64())
}

impl Connection {
    pub(crate) fn new(parts: ConnectionParts) -> Self {
        Self {
            writer: parts.writer,
            reader: Arc::new(tokio::sync::Mutex::new(parts.reader)),
            stderr: parts.stderr,
            state: Mutex::new(SessionState::default()),
            terminals: TerminalManager::default(),
            pre_tool: parts.pre_tool,
            ids: AtomicI64::new(1),
            cli_name: parts.cli_name,
            display_name: parts.display_name,
            cwd: parts.cwd,
            caller_roots: parts.caller_roots,
            base_env: parts.base_env,
            request_timeout: parts.request_timeout,
            prompt_timeout: parts.prompt_timeout,
            credentials: parts.credentials,
            active_prompt: Mutex::new(None),
        }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, SessionState> {
        lock(&self.state)
    }

    pub(crate) fn next_id(&self) -> i64 {
        self.ids.fetch_add(1, Ordering::SeqCst)
    }

    pub(crate) fn active_prompt(&self) -> MutexGuard<'_, Option<String>> {
        lock(&self.active_prompt)
    }

    fn normalize(&self, message: &Map<String, Value>) -> (String, Value) {
        if self.cli_name == "grok" {
            normalize_grok_notification(message)
        } else {
            normalize_notification(message)
        }
    }

    /// Parse one stdout line into a JSON object; blank and non-JSON lines are skipped.
    fn parse_line(&self, line: &[u8], context: &str) -> Option<Map<String, Value>> {
        let lossy = String::from_utf8_lossy(line);
        let text = lossy.trim();
        if text.is_empty() {
            return None;
        }
        // Invalid UTF-8 is skipped like any other non-JSON line.
        let parsed = std::str::from_utf8(line)
            .ok()
            .and_then(|valid| serde_json::from_str::<Value>(valid.trim()).ok());
        match parsed {
            Some(Value::Object(message)) => Some(message),
            _ => {
                log::warn!(
                    "Non-JSON line {context}: {}",
                    diagnostic_excerpt(text, &self.credentials, WARN_EXCERPT, false)
                );
                None
            }
        }
    }

    async fn eof_error(&self, method: &str) -> ClientError {
        self.stderr.wait_finished(STDERR_SETTLE).await;
        let mut message = format!("EOF while waiting for {method} response");
        if let Some(stderr) = compact_stderr(&self.stderr.snapshot(), &self.credentials) {
            message.push_str("; stderr: ");
            message.push_str(&stderr);
        }
        ClientError::UnexpectedEof(message)
    }

    /// Send a request and read until its response. Provider requests met on the way
    /// are answered under the connection callback.
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let mut reader = self.reader.lock().await;
        let id = self.next_id();
        self.writer
            .write_message(&json!({"jsonrpc": "2.0", "method": method, "params": params, "id": id}))
            .await?;
        let mut pending_session: Option<String> = None;
        loop {
            let line = match tokio::time::timeout(self.request_timeout, reader.read_line()).await {
                Err(_) => {
                    return Err(ClientError::Timeout(format!(
                        "Timed out waiting for ACP {method} response after {}s",
                        seconds(self.request_timeout)
                    )));
                }
                Ok(Err(error)) => return Err(ClientError::Io(error)),
                Ok(Ok(None)) => return Err(self.eof_error(method).await),
                Ok(Ok(Some(line))) => line,
            };
            let Some(message) = self.parse_line(&line, &format!("during {method}")) else {
                continue;
            };
            if is_request(&message) {
                requests::dispatch(self, &message, self.pre_tool.as_ref()).await;
                continue;
            }
            if let Some(response_id) = message.get("id") {
                if *response_id != json!(id) {
                    log::debug!("Ignoring stale ACP {method} response id={response_id}");
                    continue;
                }
                if let Some(error) = message.get("error") {
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    let message = match error.get("message") {
                        Some(text) => py_str(text),
                        None => error.to_string(),
                    };
                    return Err(ClientError::Protocol { code, message });
                }
                let mut result = match message.get("result") {
                    Some(Value::Object(result)) => result.clone(),
                    _ => Map::new(),
                };
                if let Some(session) = pending_session
                    && extract_session_id(&Value::Object(result.clone())).is_none()
                {
                    result.insert("sessionId".into(), json!(session));
                }
                return Ok(Value::Object(result));
            }
            if pending_session.is_none() {
                let (kind, data) = self.normalize(&message);
                if kind == "init" {
                    pending_session = extract_session_id(&data);
                }
            }
        }
    }
}

/// Map a normalized (type, data) pair onto the public event.
pub(crate) fn event_from(kind: String, data: Value) -> AcpEvent {
    match kind.as_str() {
        "tool_call" => AcpEvent::ToolCall(data),
        "tool_result" => AcpEvent::ToolResult(data),
        "result" => AcpEvent::Result {
            stats: data.get("stats").cloned().unwrap_or(Value::Null),
        },
        "error" => AcpEvent::Error {
            message: data.get("message").map(py_str).unwrap_or_default(),
            code: data.get("code").and_then(Value::as_i64),
        },
        _ => AcpEvent::Provider {
            event_type: kind,
            data,
        },
    }
}

/// An in-flight `session/prompt`. It holds the connection's read lock until the
/// matching response, EOF, a timeout or drop; a drop before completion cancels the
/// provider turn.
pub struct AcpPrompt {
    pub(crate) conn: Arc<Connection>,
    pub(crate) guard: Option<OwnedMutexGuard<LineReader>>,
    pub(crate) request_id: i64,
    pub(crate) session_id: String,
    pub(crate) pre_tool: Option<PreToolCallback>,
    pub(crate) pending: VecDeque<AcpEvent>,
}

impl AcpPrompt {
    fn finish(&mut self) {
        if self.guard.take().is_some() {
            let mut active = self.conn.active_prompt();
            if active.as_deref() == Some(self.session_id.as_str()) {
                *active = None;
            }
        }
    }

    /// The next event; `None` once the turn is complete.
    pub async fn next(&mut self) -> Option<Result<AcpEvent, ClientError>> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            let reader = self.guard.as_mut()?;
            let line =
                match tokio::time::timeout(self.conn.prompt_timeout, reader.read_line()).await {
                    Err(_) => {
                        self.finish();
                        return Some(Err(ClientError::Timeout(format!(
                            "Timed out waiting for ACP session/prompt response after {}s",
                            seconds(self.conn.prompt_timeout)
                        ))));
                    }
                    Ok(Err(error)) => {
                        self.finish();
                        return Some(Err(ClientError::Io(error)));
                    }
                    Ok(Ok(None)) => {
                        log::debug!("{} ACP stdout EOF", self.conn.display_name);
                        self.finish();
                        return None;
                    }
                    Ok(Ok(Some(line))) => line,
                };
            let context = format!("from {} ACP", self.conn.display_name);
            let Some(message) = self.conn.parse_line(&line, &context) else {
                continue;
            };
            if is_request(&message) {
                let callback = self.pre_tool.as_ref().or(self.conn.pre_tool.as_ref());
                let events = requests::dispatch(&self.conn, &message, callback).await;
                self.pending.extend(events);
                continue;
            }
            if let Some(response_id) = message.get("id") {
                if *response_id != json!(self.request_id) {
                    continue;
                }
                self.finish();
                if let Some(error) = message.get("error") {
                    return Some(Ok(AcpEvent::Error {
                        message: error.get("message").map(py_str).unwrap_or_default(),
                        code: error.get("code").and_then(Value::as_i64),
                    }));
                }
                let result = message.get("result").cloned().unwrap_or_else(|| json!({}));
                let stats = match &result {
                    Value::Object(map) if map.contains_key("stats") => map["stats"].clone(),
                    _ => result,
                };
                return Some(Ok(AcpEvent::Result { stats }));
            }
            let (kind, data) = self.conn.normalize(&message);
            return Some(Ok(event_from(kind, data)));
        }
    }
}

impl Drop for AcpPrompt {
    fn drop(&mut self) {
        if self.guard.is_none() {
            return;
        }
        self.finish();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        runtime.spawn(async move {
            let interruption = cancel_preserving_interruption(
                io::Error::new(io::ErrorKind::Interrupted, "ACP prompt dropped"),
                async || {
                    conn.writer
                        .write_message(&cancel_notification(&session_id))
                        .await
                },
            )
            .await;
            log::debug!("{interruption}");
        });
    }
}
