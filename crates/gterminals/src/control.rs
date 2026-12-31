//! Daemon-side operations on an authenticated gterm control connection.

use std::ops::{Deref, DerefMut};

use gobby_terminal::control::{ControlClient as TransportClient, reply_str, reply_u64};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

pub(crate) use gobby_terminal::control::WriteLimits;
pub use gobby_terminal::control::{
    ControlError, EVENT_QUEUE_BYTES, EVENT_QUEUE_ENTRIES, EventError, Hello, Inventory,
    MAX_CONTROL_LINE, PROTOCOL_VERSION, Snapshot, WriteKind, WriteRequest,
};

#[path = "control/composer.rs"]
mod composer;
pub use composer::ComposerInput;
#[cfg(unix)]
mod local;
#[path = "control/spawn.rs"]
mod spawn;
pub use spawn::{SpawnPrepared, SpawnRequest};
#[path = "control/write.rs"]
mod write;

/// The signal a `kill` asks the host to send. `Term` gets the grace period before SIGKILL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSignal {
    Term,
    Kill,
}

impl KillSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Term => "TERM",
            Self::Kill => "KILL",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ping {
    pub host_epoch: String,
    pub version: String,
    pub host_pid: u32,
    /// Counts the images this host epoch has run. An upgrade keeps the epoch.
    pub generation: Option<u64>,
}

/// One recipient of a `write_batch`: ordered operations on one terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBatchTarget {
    pub recipient_id: String,
    pub host_terminal_id: String,
    pub operations: Vec<WriteBatchOp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBatchOp {
    pub kind: WriteKind,
    pub data: Vec<u8>,
    pub delay_ms: u64,
}

/// The `subscribe_events` acknowledgement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Subscription {
    pub epoch: String,
    pub seq: u64,
    pub gap: bool,
    pub composer_floor: Option<u64>,
    pub composer_gap: Option<Vec<String>>,
}

impl Subscription {
    pub fn new(epoch: impl Into<String>, seq: u64, gap: bool) -> Self {
        Self {
            epoch: epoch.into(),
            seq,
            gap,
            composer_floor: None,
            composer_gap: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Input,
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    Esc,
    CtrlC,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEventKind {
    ControlWrite {
        terminal_id: String,
        host_terminal_id: String,
        connection_id: String,
    },
    TerminalExited {
        terminal_id: String,
        host_terminal_id: String,
        exit_code: Option<i32>,
    },
    HostUpgradeFailed,
    InputActivity {
        terminal_id: String,
        host_terminal_id: String,
        attachment_id: String,
        kind: InputKind,
        bytes: u64,
        interrupt: Option<Interrupt>,
        /// The write reached the child as Enter, submitting its composer.
        submit: bool,
        composer: ComposerInput,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEvent {
    pub epoch: String,
    pub seq: u64,
    pub kind: HostEventKind,
}

impl HostEvent {
    /// Decode one host event line; unknown events are refused, never skipped.
    pub fn from_value(value: &Value) -> Result<Self, EventError> {
        let event = event_str(value, "event")?;
        let kind = match event.as_str() {
            "control_write" => HostEventKind::ControlWrite {
                terminal_id: event_str(value, "terminal_id")?,
                host_terminal_id: event_str(value, "host_terminal_id")?,
                connection_id: event_str(value, "connection_id")?,
            },
            "terminal_exited" => HostEventKind::TerminalExited {
                terminal_id: event_str(value, "terminal_id")?,
                host_terminal_id: event_str(value, "host_terminal_id")?,
                exit_code: match value.get("exit_code") {
                    None | Some(Value::Null) => None,
                    Some(code) => Some(
                        code.as_i64()
                            .and_then(|code| i32::try_from(code).ok())
                            .ok_or_else(|| EventError::Malformed("exit_code".into()))?,
                    ),
                },
            },
            "host_upgrade_failed" => HostEventKind::HostUpgradeFailed,
            "input_activity" => HostEventKind::InputActivity {
                terminal_id: event_str(value, "terminal_id")?,
                host_terminal_id: event_str(value, "host_terminal_id")?,
                attachment_id: event_str(value, "attachment_id")?,
                kind: match event_str(value, "kind")?.as_str() {
                    "input" => InputKind::Input,
                    "paste" => InputKind::Paste,
                    _ => return Err(EventError::Malformed("kind".into())),
                },
                bytes: event_u64(value, "bytes")?,
                interrupt: match value.get("interrupt") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(name)) if name == "esc" => Some(Interrupt::Esc),
                    Some(Value::String(name)) if name == "ctrl_c" => Some(Interrupt::CtrlC),
                    Some(_) => return Err(EventError::Malformed("interrupt".into())),
                },
                submit: value
                    .get("submit")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| EventError::Malformed("submit".into()))?,
                composer: ComposerInput::decode(value),
            },
            _ => return Err(EventError::UnknownEvent(event)),
        };
        Ok(Self {
            epoch: event_str(value, "epoch")?,
            seq: event_u64(value, "seq")?,
            kind,
        })
    }
}

fn event_str(value: &Value, field: &str) -> Result<String, EventError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EventError::Malformed(field.into()))
}

fn event_u64(value: &Value, field: &str) -> Result<u64, EventError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| EventError::Malformed(field.into()))
}

/// Per-epoch event cursor. `accept` admits only the next contiguous sequence;
/// `commit` records what the caller has durably applied, and a resume replays
/// from the committed cursor. Every rejection leaves the cursor unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCursor {
    epoch: String,
    delivered: u64,
    committed: u64,
}

impl EventCursor {
    pub fn start(subscription: &Subscription) -> Self {
        Self {
            epoch: subscription.epoch.clone(),
            delivered: subscription.seq,
            committed: subscription.seq,
        }
    }

    /// The cursor to pass as `since` when resubscribing.
    pub fn since(&self) -> u64 {
        self.committed
    }

    pub fn accept(&mut self, event: &HostEvent) -> Result<(), EventError> {
        if event.epoch != self.epoch {
            return Err(EventError::EpochChanged {
                expected: self.epoch.clone(),
                actual: event.epoch.clone(),
            });
        }
        if event.seq <= self.delivered {
            return Err(EventError::NonMonotonic {
                last: self.delivered,
                seq: event.seq,
            });
        }
        if event.seq != self.delivered + 1 {
            return Err(self.reconcile());
        }
        self.delivered = event.seq;
        Ok(())
    }

    pub fn commit(&mut self, seq: u64) -> Result<(), EventError> {
        if seq > self.delivered {
            return Err(EventError::NonMonotonic {
                last: self.delivered,
                seq,
            });
        }
        if seq < self.committed {
            return Err(EventError::NonMonotonic {
                last: self.committed,
                seq,
            });
        }
        self.committed = seq;
        Ok(())
    }

    /// Adopt a resubscription made with `since()`. A changed epoch or a host
    /// that cannot replay from the cursor requires reconciliation. Resubscribe
    /// on a fresh connection: see [`ControlClient::subscribe_events`].
    pub fn resume(&mut self, subscription: &Subscription) -> Result<(), EventError> {
        if subscription.epoch != self.epoch {
            return Err(EventError::EpochChanged {
                expected: self.epoch.clone(),
                actual: subscription.epoch.clone(),
            });
        }
        if subscription.gap || subscription.seq < self.committed {
            return Err(self.reconcile());
        }
        self.delivered = self.committed;
        Ok(())
    }

    fn reconcile(&self) -> EventError {
        EventError::ReconcileRequired {
            epoch: self.epoch.clone(),
            cursor: self.committed,
        }
    }
}

/// Adds host lifecycle and typed event operations to the shared control client.
#[derive(Debug)]
pub struct ControlClient<S>(TransportClient<S>);

impl<S> Deref for ControlClient<S> {
    type Target = TransportClient<S>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S> DerefMut for ControlClient<S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> ControlClient<S> {
    pub fn new(stream: S) -> Self {
        Self(TransportClient::new(stream))
    }

    pub async fn list(&mut self) -> Result<Inventory, ControlError> {
        self.0.list().await
    }

    pub async fn snapshot(
        &mut self,
        host_terminal_id: &str,
        mode: &str,
        max_bytes: usize,
        max_lines: usize,
    ) -> Result<Snapshot, ControlError> {
        self.0
            .snapshot(host_terminal_id, mode, max_bytes, max_lines)
            .await
    }

    pub async fn ping(&mut self) -> Result<Ping, ControlError> {
        let reply = self.request("ping", json!({})).await?;
        let host_epoch = reply_str(&reply, "host_epoch")?;
        self.require_epoch(&host_epoch)?;
        Ok(Ping {
            host_epoch,
            version: reply_str(&reply, "version")?,
            host_pid: reply_u64(&reply, "host_pid")?
                .try_into()
                .map_err(|_| ControlError::Malformed("host_pid".into()))?,
            generation: reply.get("generation").and_then(Value::as_u64),
        })
    }

    pub async fn host_shutdown(&mut self, grace_ms: u64) -> Result<Value, ControlError> {
        self.mutating("host_shutdown", json!({"grace_ms": grace_ms}))
            .await
    }

    pub async fn kill(
        &mut self,
        host_terminal_id: &str,
        grace_ms: u64,
    ) -> Result<(), ControlError> {
        self.kill_signal(host_terminal_id, grace_ms, KillSignal::Term)
            .await
    }

    pub async fn kill_signal(
        &mut self,
        host_terminal_id: &str,
        grace_ms: u64,
        signal: KillSignal,
    ) -> Result<(), ControlError> {
        let fields = json!({
            "host_terminal_id": host_terminal_id,
            "grace_ms": grace_ms,
            "signal": signal.as_str(),
        });
        self.mutating("kill", fields).await.map(drop)
    }

    /// A TERM kill that returns the host's `killed` field: true only once the host proved
    /// the group gone, false when it held no such slot.
    pub async fn kill_reporting(
        &mut self,
        host_terminal_id: &str,
        grace_ms: u64,
    ) -> Result<bool, ControlError> {
        self.kill_reporting_with_signal(host_terminal_id, grace_ms, KillSignal::Term)
            .await
    }

    pub async fn kill_reporting_with_signal(
        &mut self,
        host_terminal_id: &str,
        grace_ms: u64,
        signal: KillSignal,
    ) -> Result<bool, ControlError> {
        let fields = json!({
            "host_terminal_id": host_terminal_id,
            "grace_ms": grace_ms,
            "signal": signal.as_str(),
        });
        self.mutating("kill", fields)
            .await?
            .get("killed")
            .and_then(Value::as_bool)
            .ok_or_else(|| ControlError::Malformed("killed".into()))
    }

    pub async fn resize(
        &mut self,
        host_terminal_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), ControlError> {
        self.mutating(
            "resize",
            json!({"host_terminal_id": host_terminal_id, "rows": rows, "cols": cols}),
        )
        .await
        .map(drop)
    }

    pub async fn reserve_observer(
        &mut self,
        terminal_id: &str,
        reserve_key: &str,
    ) -> Result<Value, ControlError> {
        self.request(
            "reserve_observer",
            json!({"terminal_id": terminal_id, "reserve_key": reserve_key}),
        )
        .await
    }

    pub async fn release_observer(
        &mut self,
        reservation_id: &str,
        reserve_key: &str,
    ) -> Result<Value, ControlError> {
        self.request(
            "release_observer",
            json!({"reservation_id": reservation_id, "reserve_key": reserve_key}),
        )
        .await
    }

    /// Subscribe this connection to host events, replaying after `since`.
    /// Subscribe once per connection. Each call adds another host-side
    /// subscriber on this connection, so a second subscribe double-delivers
    /// every later event and its replay collides with events already
    /// buffered here; resume with [`EventCursor::resume`] on a fresh client.
    pub async fn subscribe_events(
        &mut self,
        since: Option<u64>,
    ) -> Result<Subscription, ControlError> {
        let fields = since.map_or_else(|| json!({}), |since| json!({"since": since}));
        let reply = self.request("subscribe_events", fields).await?;
        let epoch = reply_str(&reply, "epoch")?;
        self.require_epoch(&epoch)?;
        let seq = reply_u64(&reply, "seq")?;
        let gap = reply.get("gap").and_then(Value::as_bool);
        Ok(Subscription {
            epoch,
            seq,
            gap: gap.unwrap_or(true),
            composer_floor: reply.get("composer_floor").and_then(Value::as_u64),
            composer_gap: if gap == Some(true) {
                composer::decode_gap(reply.get("composer_gap"), since, seq)
            } else {
                None
            },
        })
    }

    /// The next event, in arrival order. A reply with no request pending is
    /// a protocol violation.
    pub async fn next_event(&mut self) -> Result<HostEvent, ControlError> {
        Ok(HostEvent::from_value(&self.next_event_value().await?)?)
    }

    async fn mutating(&mut self, method: &str, fields: Value) -> Result<Value, ControlError> {
        self.0.mutate_with_limits(method, fields, None).await
    }
}
