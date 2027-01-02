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

use super::content::normalize_notification;
use super::diagnostics::{compact_stderr, redact, redacted_repr};
use super::filesystem::Root;
use super::grok::normalize_grok_notification;
use super::session::{SessionState, extract_session_id};
use super::terminal::TerminalManager;
use super::transport::{LineReader, StderrDrain, Writer};
use super::{AcpEvent, ChildEnvironment, ClientError, PreToolCallback, requests};

const DEFAULT_PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_SETTLE: Duration = Duration::from_millis(100);

/// Explicit positive override, else a positive environment value, else 120 s
/// (rulings §11). A value `Duration` cannot represent (NaN, infinity, or a finite
/// value past its range) is unusable, like a nonpositive one, so precedence falls
/// through to the next source.
pub fn prompt_idle_timeout(explicit: Option<f64>, environment: Option<&OsStr>) -> Duration {
    let usable = |seconds: f64| {
        (seconds > 0.0)
            .then(|| Duration::try_from_secs_f64(seconds).ok())
            .flatten()
    };
    explicit
        .and_then(usable)
        .or_else(|| {
            environment
                .and_then(OsStr::to_str)
                .and_then(|text| text.trim().parse::<f64>().ok())
                .and_then(usable)
        })
        .unwrap_or(DEFAULT_PROMPT_TIMEOUT)
}

/// Send the provider cancellation, keeping the caller's interruption as the outcome
/// even when the cancellation write fails.
pub(crate) async fn cancel_preserving_interruption(
    interruption: io::Error,
    cancel: impl AsyncFnOnce() -> io::Result<()>,
) -> io::Error {
    if cancel().await.is_err() {
        tracing::debug!("ACP session/cancel failed during prompt cancellation");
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
    /// `cwd` as a filesystem root, used while no session is active.
    pub(crate) cwd_root: Option<Root>,
    pub(crate) caller_roots: Vec<Root>,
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
    /// `cwd` as a filesystem root, used while no session is active.
    pub(crate) cwd_root: Option<Root>,
    pub(crate) caller_roots: Vec<Root>,
    pub(crate) base_env: ChildEnvironment,
    pub(crate) request_timeout: Duration,
    pub(crate) prompt_timeout: Duration,
    pub(crate) credentials: Vec<String>,
    /// The watchdog host every terminal tree runs under.
    pub(crate) supervisor: super::SupervisorCommand,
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
            terminals: TerminalManager::new(parts.supervisor),
            pre_tool: parts.pre_tool,
            ids: AtomicI64::new(1),
            cli_name: parts.cli_name,
            display_name: parts.display_name,
            cwd: parts.cwd,
            cwd_root: parts.cwd_root,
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
            let (kind, mut data) = normalize_notification(message);
            if self.cli_name == "agy" && matches!(kind.as_str(), "tool_call" | "tool_result") {
                let update = &message.get("params").unwrap_or(&Value::Null)["update"];
                let declared_name = update["name"].as_str();
                let input = update["rawInput"].as_object();
                let parsed = declared_name.zip(input).and_then(|(name, args)| {
                    super::normalize_agy_acp_tool(name, update["kind"].as_str(), args)
                });
                if let Some((name, input)) = parsed {
                    data["tool_name"] = json!(name);
                    data["tool_input"] = Value::Object(input);
                } else if declared_name.is_some() || input.is_some() {
                    data["agy_shape_unproved"] = json!(true);
                }
                data["agy_preflight"] = json!(
                    update["rawOutput"].is_null()
                        && update["content"].is_null()
                        && ((update["sessionUpdate"] == "tool_call"
                            && update["status"] == "in_progress")
                            || (update["sessionUpdate"] == "tool_call_update"
                                && update["status"] == "pending"))
                );
            }
            (kind, data)
        }
    }

    /// Parse one stdout line into a JSON object; blank and non-JSON lines are skipped.
    fn parse_line(line: &[u8], phase: &'static str) -> Option<Map<String, Value>> {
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
                tracing::warn!(phase, bytes = line.len(), "Non-JSON ACP line");
                None
            }
        }
    }

    /// Python `err.get("message", str(err))` with admitted credentials redacted.
    /// A string is shown as is and any other value as its Python `str()`, which for
    /// a container is its repr; redaction runs before that escaping.
    pub(crate) fn error_message(&self, error: &Value) -> String {
        match error.get("message").unwrap_or(error) {
            Value::String(text) => redact(text, &self.credentials),
            other => redacted_repr(other, &self.credentials),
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
            let Some(message) = Self::parse_line(&line, "request") else {
                continue;
            };
            if is_request(&message) {
                // No consumer reads events here, so an authorized write runs at once.
                let (_, write) = requests::dispatch(self, &message, self.pre_tool.as_ref()).await;
                if let Some(write) = write {
                    write.complete(self).await;
                }
                continue;
            }
            if let Some(response_id) = message.get("id") {
                if *response_id != json!(id) {
                    tracing::debug!(
                        target: "gobby.acp",
                        bytes = response_id.to_string().len(),
                        "Ignoring stale ACP response"
                    );
                    continue;
                }
                if let Some(error) = message.get("error") {
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    let message = self.error_message(error);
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

/// Map a normalized (type, data) pair onto the public event. Error text is
/// diagnostic, so admitted credentials are redacted from it.
pub(crate) fn event_from(kind: String, data: Value, credentials: &[String]) -> AcpEvent {
    match kind.as_str() {
        "tool_call" => AcpEvent::ToolCall(data),
        "tool_result" => AcpEvent::ToolResult(data),
        "result" => AcpEvent::Result {
            stats: data.get("stats").cloned().unwrap_or(Value::Null),
        },
        "error" => AcpEvent::Error {
            message: match data.get("message") {
                Some(Value::String(text)) => redact(text, credentials),
                Some(other) => redacted_repr(other, credentials),
                None => String::new(),
            },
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
    pub(crate) scoped_cancel: Option<tokio::sync::watch::Receiver<bool>>,
    pub(crate) agy_turn: Option<super::AgyReceiptTurn>,
    // If polling next() is interrupted during the callback, resume or drop
    // rejects this request instead of leaving the provider waiting for it.
    pub(crate) pending_permission: Option<Value>,
    pub(crate) permission_closed: bool,
    pub(crate) read_ahead: VecDeque<io::Result<Option<Vec<u8>>>>,
    pub(crate) pending: VecDeque<AcpEvent>,
    /// An authorized write that runs once its queued call event is delivered.
    pub(crate) write: Option<requests::PendingWrite>,
}

impl AcpPrompt {
    /// Apply the connection's credential redaction before showing diagnostic text.
    pub fn redact_diagnostic(&self, value: &str) -> String {
        redact(value, &self.conn.credentials)
    }

    fn release_active(&self) {
        let mut active = self.conn.active_prompt();
        if active.as_deref() == Some(self.session_id.as_str()) {
            *active = None;
        }
    }

    fn finish(&mut self) {
        self.agy_turn.take();
        if self.guard.take().is_some() {
            self.release_active();
        }
    }

    async fn scoped_permission<'a>(&mut self, message: &'a Map<String, Value>) -> Option<&'a str> {
        if self.permission_closed {
            return None;
        }
        let cancelled = self.scoped_cancel.as_mut()?;
        let reader = self.guard.as_mut()?;
        let callback = self.pre_tool.as_ref();
        let id = message.get("id")?;
        if !(id.is_i64() || id.is_u64() || id.is_string()) {
            return None;
        }
        let decision = requests::scoped_permission_option(
            &self.conn,
            message,
            callback,
            &self.session_id,
            cancelled,
        );
        tokio::pin!(decision);
        // The provider can finish while application policy is still deciding.
        // Read ahead to reject the pending permission on finish, EOF or overflow.
        let mut buffered_bytes = self
            .read_ahead
            .iter()
            .filter_map(|frame| frame.as_ref().ok().and_then(Option::as_ref).map(Vec::len))
            .sum::<usize>();
        loop {
            tokio::select! {
                biased;
                frame = reader.read_line() => {
                    if let Ok(Some(line)) = &frame {
                        buffered_bytes += line.len();
                        if buffered_bytes > 16 * 1024 * 1024 || self.read_ahead.len() >= 64 {
                            self.read_ahead.push_back(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "ACP permission backlog limit exceeded",
                            )));
                            self.permission_closed = true;
                            return None;
                        }
                        self.permission_closed = serde_json::from_slice::<Map<String, Value>>(line)
                            .is_ok_and(|message| {
                                !is_request(&message)
                                    && message.get("id").and_then(Value::as_i64) == Some(self.request_id)
                            });
                    } else {
                        self.permission_closed = true;
                    }
                    self.read_ahead.push_back(frame);
                    if self.permission_closed {
                        return None;
                    }
                }
                option = &mut decision => return option,
            }
        }
    }

    /// The next event; `None` once the turn is complete.
    pub async fn next(&mut self) -> Option<Result<AcpEvent, ClientError>> {
        if let Some(id) = self.pending_permission.take() {
            requests::write_permission_outcome(&self.conn, &id, None).await;
        }
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            if let Some(write) = self.write.take() {
                return Some(Ok(write.complete(&self.conn).await));
            }
            let reader = self.guard.as_mut()?;
            let frame = match self.read_ahead.pop_front() {
                Some(buffered) => Ok(buffered),
                None => tokio::time::timeout(self.conn.prompt_timeout, reader.read_line()).await,
            };
            let line = match frame {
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
                    tracing::debug!(target: "gobby.acp", "ACP stdout EOF");
                    self.finish();
                    return None;
                }
                Ok(Ok(Some(line))) => line,
            };
            let Some(message) = Connection::parse_line(&line, "prompt") else {
                continue;
            };
            if is_request(&message) {
                let callback = self.pre_tool.as_ref().or(self.conn.pre_tool.as_ref());
                if self.scoped_cancel.is_some()
                    && message.get("method").and_then(Value::as_str)
                        == Some("session/request_permission")
                {
                    let id = message["id"].clone();
                    self.pending_permission = Some(id.clone());
                    let option = self.scoped_permission(&message).await;
                    let option = option.filter(|_| {
                        self.scoped_cancel
                            .as_ref()
                            .is_some_and(|cancelled| !*cancelled.borrow())
                    });
                    self.pending_permission = None;
                    requests::write_permission_outcome(&self.conn, &id, option).await;
                    continue;
                }
                if self.permission_closed {
                    self.conn
                        .writer
                        .error(&message["id"], -32000, "ACP prompt finished")
                        .await;
                    continue;
                }
                let (events, write) = requests::dispatch(&self.conn, &message, callback).await;
                self.pending.extend(events);
                self.write = write;
                continue;
            }
            if let Some(response_id) = message.get("id") {
                if *response_id != json!(self.request_id) {
                    continue;
                }
                self.finish();
                if let Some(error) = message.get("error") {
                    return Some(Ok(AcpEvent::Error {
                        message: self.conn.error_message(error),
                        code: error.get("code").and_then(Value::as_i64),
                    }));
                }
                // Python: a non-object result is `{}`, then `result.get("stats", result)`.
                let stats = match message.get("result") {
                    Some(Value::Object(result)) => result
                        .get("stats")
                        .cloned()
                        .unwrap_or_else(|| Value::Object(result.clone())),
                    _ => json!({}),
                };
                return Some(Ok(AcpEvent::Result { stats }));
            }
            let (kind, data) = self.conn.normalize(&message);
            return Some(Ok(event_from(kind, data, &self.conn.credentials)));
        }
    }
}

impl Drop for AcpPrompt {
    /// Cancel an unfinished turn. The reader guard moves into the cancel task and
    /// is released only after the cancel is written, so the session's next prompt,
    /// which must take that guard first, cannot reach the provider ahead of it. An
    /// undelivered write is discarded unrun, as when Python closes the generator.
    fn drop(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        self.release_active();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let pending_permission = self.pending_permission.take();
        runtime.spawn(async move {
            if let Some(id) = pending_permission {
                requests::write_permission_outcome(&conn, &id, None).await;
            }
            let interruption = cancel_preserving_interruption(
                io::Error::new(io::ErrorKind::Interrupted, "ACP prompt dropped"),
                async || {
                    conn.writer
                        .write_message(&cancel_notification(&session_id))
                        .await
                },
            )
            .await;
            drop(guard);
            tracing::debug!(target: "gobby.acp", error_kind = ?interruption.kind(), "ACP prompt interrupted");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrepresentable_prompt_timeouts_fall_through_without_panicking() {
        let huge = Duration::MAX.as_secs_f64();
        assert_eq!(
            prompt_idle_timeout(Some(huge), Some(OsStr::new("7"))),
            Duration::from_secs(7)
        );
        assert_eq!(
            prompt_idle_timeout(Some(1e300), Some(OsStr::new("1e300"))),
            DEFAULT_PROMPT_TIMEOUT
        );
        assert_eq!(
            prompt_idle_timeout(Some(2.5), Some(OsStr::new("7"))),
            Duration::from_secs_f64(2.5)
        );
    }
}
