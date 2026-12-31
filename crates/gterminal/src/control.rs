//! Client and transport for the gterm newline-delimited JSON control socket.

use std::collections::VecDeque;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::{sleep_until, Duration, Instant};

#[cfg(unix)]
mod local;
mod write;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_CONTROL_LINE: usize = 2 * 1024 * 1024;
pub const EVENT_QUEUE_ENTRIES: usize = 256;
pub const EVENT_QUEUE_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("control connection is not authenticated")]
    NotAuthenticated,
    #[error("host protocol {host:?} is unsupported")]
    UnsupportedProtocol { host: Option<u32> },
    #[error("host does not support clean spawn environments")]
    UnsupportedCleanSpawnEnvironment,
    #[error("reply id {actual} does not match request id {expected}")]
    UnexpectedResponseId { expected: String, actual: String },
    #[error("host refused: {error}")]
    Host {
        error: String,
        code: Option<String>,
        detail: Option<String>,
    },
    #[error("host epoch changed: expected {expected}, got {actual}")]
    EpochChanged { expected: String, actual: String },
    #[error("snapshot_mode_mismatch: requested {expected}, host replied {actual}")]
    SnapshotModeMismatch { expected: String, actual: String },
    #[error("malformed host line: {0}")]
    Malformed(String),
    /// A request over the ceiling, refused before any byte is written.
    #[error("request exceeds the control line ceiling")]
    RequestTooLarge,
    /// A reply over the ceiling, read after the request was written.
    #[error("control line exceeds the control line ceiling")]
    LineTooLong,
    #[error("event buffer overflow")]
    EventOverflow,
    #[error("control connection closed")]
    Closed,
    #[error(transparent)]
    Event(#[from] EventError),
    /// The transport accepted zero bytes of the request.
    #[error("control request was not sent: {0}")]
    NotSent(std::io::Error),
    #[error("host write admission deadline exceeded")]
    AdmissionTimeout,
    #[error("host write acknowledgement deadline exceeded")]
    AckTimeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventError {
    #[error("event epoch changed: expected {expected}, got {actual}")]
    EpochChanged { expected: String, actual: String },
    #[error("event seq {seq} is not after {last}")]
    NonMonotonic { last: u64, seq: u64 },
    #[error("events after {cursor} in {epoch} are not replayable; reconcile required")]
    ReconcileRequired { epoch: String, cursor: u64 },
    #[error("unknown host event {0:?}")]
    UnknownEvent(String),
    #[error("malformed host event: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hello {
    pub host_epoch: String,
    pub version: String,
    pub protocol_version: u32,
    /// The frame protocol the host speaks; a host may omit it.
    pub frame_protocol_version: Option<u32>,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inventory {
    pub epoch: String,
    pub seq: u64,
    pub terminals: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub mode: String,
    pub text: String,
    pub truncated: bool,
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Text,
    Key,
    Paste,
    Input,
}

impl WriteKind {
    /// The host wire name for this input kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Key => "key",
            Self::Paste => "paste",
            Self::Input => "input",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    pub host_terminal_id: String,
    pub kind: WriteKind,
    pub data: Vec<u8>,
    pub submit: Option<bool>,
}

/// Bounds for the admission and acknowledgement phases of a control write.
#[derive(Clone, Copy)]
pub struct WriteLimits {
    pub admission: Instant,
    pub acknowledgement: Duration,
}

/// Host errors that leave the connection's `operation_seq` unconsumed.
const UNCONSUMED_SEQ_ERRORS: &[&str] =
    &["operation_gap", "operation_seq_required", "host_draining"];

/// A control-socket client over any byte stream. Requests are issued one at
/// a time, so state-changing verbs carry this connection's monotonic
/// `operation_seq` in order. Event lines that arrive while a reply is awaited
/// are buffered within gterm's event queue ceilings.
///
/// Not cancellation-safe: dropping an in-flight request future can leave a
/// partial line, an unread reply, or `operation_seq` out of step with the
/// host's ledger. Discard the client after a cancelled request or a ledger
/// error (`operation_expired`, `operation_conflict`). One known divergence:
/// the host can return `host_draining` for `spawn` after it has recorded the
/// seq; this client treats that error as unconsumed, so its next state-changing
/// request reuses the seq and gets `operation_conflict` once.
#[derive(Debug)]
pub struct ControlClient<S> {
    stream: BufReader<S>,
    next_id: u64,
    next_seq: u64,
    host_epoch: Option<String>,
    connection_id: Option<String>,
    frame_protocol_version: Option<u32>,
    capabilities: Vec<String>,
    events: VecDeque<Value>,
    event_bytes: usize,
}

impl<S: AsyncRead + AsyncWrite + Unpin> ControlClient<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream: BufReader::new(stream),
            next_id: 1,
            next_seq: 1,
            host_epoch: None,
            connection_id: None,
            frame_protocol_version: None,
            capabilities: Vec::new(),
            events: VecDeque::new(),
            event_bytes: 0,
        }
    }

    pub fn host_epoch(&self) -> Option<&str> {
        self.host_epoch.as_deref()
    }

    pub fn connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }

    /// What the host offered in its hello reply; empty before one.
    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    /// The frame protocol the greeted host reported.
    pub fn frame_protocol_version(&self) -> Option<u32> {
        self.frame_protocol_version
    }

    /// Reads a bounded snapshot of one host terminal. A reply in another mode is refused.
    pub async fn snapshot(
        &mut self,
        host_terminal_id: &str,
        mode: &str,
        max_bytes: usize,
        max_lines: usize,
    ) -> Result<Snapshot, ControlError> {
        let reply = self
            .request(
                "snapshot",
                json!({
                    "host_terminal_id": host_terminal_id,
                    "mode": mode,
                    "max_bytes": max_bytes,
                    "max_lines": max_lines,
                }),
            )
            .await?;
        let actual = reply_str(&reply, "mode")?;
        if actual != mode {
            return Err(ControlError::SnapshotModeMismatch {
                expected: mode.into(),
                actual,
            });
        }
        Ok(Snapshot {
            mode: actual,
            text: reply_str(&reply, "text")?,
            truncated: reply
                .get("truncated")
                .and_then(Value::as_bool)
                .ok_or_else(|| ControlError::Malformed("truncated".into()))?,
            dropped_bytes: reply_optional_u64(&reply, "dropped_bytes")?,
            total_bytes: reply_optional_u64(&reply, "total_bytes")?,
        })
    }

    pub async fn hello(&mut self, control_token: &str) -> Result<Hello, ControlError> {
        let reply = self
            .roundtrip(
                "hello",
                json!({"protocol_version": PROTOCOL_VERSION, "control_token": control_token}),
            )
            .await?;
        let version = reply
            .get("protocol_version")
            .and_then(Value::as_u64)
            .map(|version| u32::try_from(version).unwrap_or(u32::MAX));
        if version != Some(PROTOCOL_VERSION) {
            return Err(ControlError::UnsupportedProtocol { host: version });
        }
        let hello = Hello {
            host_epoch: reply_str(&reply, "host_epoch")?,
            version: reply_str(&reply, "version")?,
            protocol_version: PROTOCOL_VERSION,
            frame_protocol_version: reply
                .get("frame_protocol_version")
                .and_then(Value::as_u64)
                .and_then(|version| u32::try_from(version).ok()),
            capabilities: reply
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        };
        self.host_epoch = Some(hello.host_epoch.clone());
        self.connection_id = reply
            .get("connection_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        self.capabilities.clone_from(&hello.capabilities);
        self.frame_protocol_version = hello.frame_protocol_version;
        Ok(hello)
    }

    pub async fn list(&mut self) -> Result<Inventory, ControlError> {
        let reply = self.request("list", json!({})).await?;
        let epoch = reply_str(&reply, "epoch")?;
        self.require_epoch(&epoch)?;
        Ok(Inventory {
            epoch,
            seq: reply_u64(&reply, "seq")?,
            terminals: reply
                .get("terminals")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| ControlError::Malformed("terminals".into()))?,
        })
    }

    /// The next event, in arrival order. A reply with no request pending is
    /// a protocol violation.
    pub async fn next_event_value(&mut self) -> Result<Value, ControlError> {
        Ok(match self.events.pop_front() {
            Some(value) => {
                self.event_bytes -= encoded_len(&value);
                value
            }
            None => {
                let value = self.read_line().await?;
                if !is_event(&value) {
                    return Err(ControlError::Malformed("reply without a request".into()));
                }
                value
            }
        })
    }

    /// Checks a reply against the epoch recorded by hello.
    pub fn require_epoch(&self, epoch: &str) -> Result<(), ControlError> {
        match &self.host_epoch {
            Some(expected) if expected != epoch => Err(ControlError::EpochChanged {
                expected: expected.clone(),
                actual: epoch.to_owned(),
            }),
            _ => Ok(()),
        }
    }

    /// Sends an authenticated, sequenced host command with optional write deadlines.
    pub async fn mutate_with_limits(
        &mut self,
        method: &str,
        mut fields: Value,
        limits: Option<WriteLimits>,
    ) -> Result<Value, ControlError> {
        if self.host_epoch.is_none() {
            return Err(ControlError::NotAuthenticated);
        }
        let seq = self.next_seq;
        fields
            .as_object_mut()
            .ok_or_else(|| ControlError::Malformed("request fields".into()))?
            .insert("operation_seq".into(), json!(seq));
        let result = self.roundtrip_with_limits(method, fields, limits).await;
        let consumed = match &result {
            Ok(_) => true,
            Err(ControlError::Host { error, .. }) => {
                !UNCONSUMED_SEQ_ERRORS.contains(&error.as_str())
            }
            Err(_) => false,
        };
        if consumed {
            self.next_seq = seq + 1;
        }
        result
    }

    /// Sends an authenticated read or subscription request on this connection.
    pub async fn request(&mut self, method: &str, fields: Value) -> Result<Value, ControlError> {
        if self.host_epoch.is_none() {
            return Err(ControlError::NotAuthenticated);
        }
        self.roundtrip(method, fields).await
    }

    async fn roundtrip(&mut self, method: &str, fields: Value) -> Result<Value, ControlError> {
        self.roundtrip_with_limits(method, fields, None).await
    }

    async fn roundtrip_with_limits(
        &mut self,
        method: &str,
        mut fields: Value,
        limits: Option<WriteLimits>,
    ) -> Result<Value, ControlError> {
        let id = self.next_id.to_string();
        self.next_id += 1;
        let object = fields
            .as_object_mut()
            .ok_or_else(|| ControlError::Malformed("request fields".into()))?;
        object.insert("id".into(), json!(id));
        object.insert("method".into(), json!(method));
        let mut line =
            serde_json::to_vec(&fields).map_err(|err| ControlError::Malformed(err.to_string()))?;
        line.push(b'\n');
        if line.len() > MAX_CONTROL_LINE {
            return Err(ControlError::RequestTooLarge);
        }
        let first_write = self.stream.write(&line);
        let accepted = match limits {
            Some(limits) => tokio::select! {
                biased;
                () = sleep_until(limits.admission) => return Err(ControlError::AdmissionTimeout),
                result = first_write => result,
            },
            None => first_write.await,
        }
        .map_err(ControlError::NotSent)?;
        if accepted == 0 {
            return Err(ControlError::NotSent(std::io::ErrorKind::WriteZero.into()));
        }

        let finish = self.finish_roundtrip(&id, &line[accepted..], limits.is_some());
        match limits {
            Some(limits) => tokio::select! {
                biased;
                () = sleep_until(Instant::now() + limits.acknowledgement) => Err(ControlError::AckTimeout),
                result = finish => result,
            },
            None => finish.await,
        }
    }

    async fn finish_roundtrip(
        &mut self,
        id: &str,
        remaining: &[u8],
        bounded_write: bool,
    ) -> Result<Value, ControlError> {
        self.stream.write_all(remaining).await?;
        self.stream.flush().await?;
        loop {
            let reply = self.read_line().await?;
            if is_event(&reply) {
                self.buffer_event(reply)?;
                continue;
            }
            match reply.get("id") {
                Some(Value::String(actual)) if actual == id => {}
                Some(actual) => {
                    return Err(ControlError::UnexpectedResponseId {
                        expected: id.into(),
                        actual: if bounded_write {
                            "unexpected".into()
                        } else {
                            actual.to_string()
                        },
                    });
                }
                // gterm sends id-less errors only for unparseable lines.
                None => {
                    if !bounded_write {
                        raise_for_reply(&reply)?;
                    }
                    return Err(ControlError::Malformed("reply without id".into()));
                }
            }
            raise_for_reply(&reply)?;
            return Ok(reply);
        }
    }

    fn buffer_event(&mut self, event: Value) -> Result<(), ControlError> {
        let bytes = encoded_len(&event);
        if self.events.len() >= EVENT_QUEUE_ENTRIES || self.event_bytes + bytes > EVENT_QUEUE_BYTES
        {
            return Err(ControlError::EventOverflow);
        }
        self.event_bytes += bytes;
        self.events.push_back(event);
        Ok(())
    }

    async fn read_line(&mut self) -> Result<Value, ControlError> {
        let mut line = Vec::new();
        let limit = MAX_CONTROL_LINE as u64 + 1;
        let read = (&mut self.stream)
            .take(limit)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            return Err(ControlError::Closed);
        }
        // gterm counts the newline toward MAX_CONTROL_LINE.
        if line.len() > MAX_CONTROL_LINE {
            return Err(ControlError::LineTooLong);
        }
        if line.last() != Some(&b'\n') {
            return Err(ControlError::Closed);
        }
        serde_json::from_slice(&line).map_err(|err| ControlError::Malformed(err.to_string()))
    }
}

fn is_event(value: &Value) -> bool {
    value.get("event").is_some() && value.get("id").is_none()
}

fn encoded_len(value: &Value) -> usize {
    value.to_string().len()
}

fn raise_for_reply(reply: &Value) -> Result<(), ControlError> {
    if reply.get("ok") != Some(&Value::Bool(false)) {
        return Ok(());
    }
    let text = |field: &str| reply.get(field).and_then(Value::as_str).map(str::to_owned);
    Err(ControlError::Host {
        error: text("error").unwrap_or_else(|| "error".into()),
        code: text("code"),
        detail: text("detail"),
    })
}

/// Reads a required string field from a control reply.
pub fn reply_str(reply: &Value, field: &str) -> Result<String, ControlError> {
    reply
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ControlError::Malformed(field.into()))
}

fn reply_optional_u64(reply: &Value, field: &str) -> Result<Option<u64>, ControlError> {
    match reply.get(field) {
        Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| ControlError::Malformed(field.into())),
        None => Err(ControlError::Malformed(field.into())),
    }
}

/// Reads a required unsigned integer field from a control reply.
pub fn reply_u64(reply: &Value, field: &str) -> Result<u64, ControlError> {
    reply
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| ControlError::Malformed(field.into()))
}
