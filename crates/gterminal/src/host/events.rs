//! Bounded, replayable control-plane lifecycle events.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use super::activity::InputEffect;
use super::backpressure;
use crate::protocol::EVENT_QUEUE_ENTRIES;

struct EventSubscriber {
    tx: mpsc::Sender<Value>,
    queued_bytes: Arc<AtomicUsize>,
}

struct EventState {
    seq: u64,
    ring: VecDeque<(u64, usize, Value)>,
    ring_bytes: usize,
    subscribers: Vec<EventSubscriber>,
    composers: ComposerChanges,
}

/// Last possible composer change per terminal, independent of viewer traffic
/// evicting the event ring. Only cursors at or above `floor` have full coverage.
#[derive(Default)]
struct ComposerChanges {
    floor: u64,
    last: BTreeMap<String, u64>,
}

impl ComposerChanges {
    fn observe(&mut self, seq: u64, event: &Value) {
        match event["event"].as_str() {
            Some("input_activity")
                if event["effect"] == "control"
                    && event["submit"].as_bool() == Some(false)
                    && event.get("interrupt") == Some(&Value::Null) =>
            {
                return;
            }
            Some("input_activity" | "terminal_exited" | "control_write") => {}
            _ => {
                self.floor = seq;
                return;
            }
        }
        // Bound the retained keys and the subscription reply, including for
        // clients that supply an unusually large terminal identifier.
        let Some(id) = event["terminal_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
        else {
            self.floor = seq;
            return;
        };
        if let Some(last) = self.last.get_mut(id) {
            *last = seq;
            return;
        }
        self.last.insert(id.to_owned(), seq);
        if self.last.len() > EVENT_QUEUE_ENTRIES {
            let oldest = self.last.values().copied().min().unwrap_or(seq);
            self.floor = self.floor.max(oldest);
            self.last.retain(|_, last| *last > self.floor);
        }
    }

    fn gap(&self, since: u64, through: u64) -> Option<Value> {
        if since < self.floor || since > through {
            return None;
        }
        let changed: Vec<_> = self
            .last
            .iter()
            .filter(|(_, last)| **last > since)
            .map(|(id, _)| id)
            .collect();
        Some(json!({"since": since, "through": through, "changed": changed}))
    }
}

#[derive(Clone)]
pub(crate) struct HostEvents {
    epoch: String,
    event_queue_bytes: usize,
    state: Arc<Mutex<EventState>>,
}

/// One accepted `Input`/`Paste` from an attached frame stream.
pub(crate) struct InputActivity {
    pub edits: Option<Vec<super::edits::Edit>>,
    pub effect: InputEffect,
    pub terminal_id: String,
    pub host_terminal_id: String,
    /// The client attachment name the stream bound, or empty when unbound.
    pub attachment_id: String,
    /// `"input"` or `"paste"`.
    pub kind: &'static str,
    pub bytes: usize,
    /// `"esc"` or `"ctrl_c"` when the whole `Input` payload was that one byte.
    pub interrupt: Option<&'static str>,
    /// Whether the write reached the child as Enter, submitting its composer.
    pub submit: bool,
}

pub(crate) struct EventReceiver {
    rx: mpsc::Receiver<Value>,
    queued_bytes: Arc<AtomicUsize>,
}

impl EventReceiver {
    pub async fn recv(&mut self) -> Option<Value> {
        let value = self.rx.recv().await?;
        self.queued_bytes
            .fetch_sub(encoded_len(&value), Ordering::AcqRel);
        Some(value)
    }
}

impl HostEvents {
    pub fn new(epoch: String, event_queue_bytes: usize) -> Self {
        Self {
            epoch,
            event_queue_bytes,
            state: Arc::new(Mutex::new(EventState {
                seq: 0,
                ring: VecDeque::new(),
                ring_bytes: 0,
                subscribers: Vec::new(),
                composers: ComposerChanges::default(),
            })),
        }
    }

    /// Rebuilds the log a host upgrade carried: `cursor` is the last issued
    /// seq and each ring event keeps the `seq` it was emitted with, so
    /// `subscribe(since)` replays and reports gaps as the earlier image did.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub fn restore(
        epoch: String,
        event_queue_bytes: usize,
        cursor: u64,
        ring: Vec<Value>,
    ) -> std::io::Result<Self> {
        let mut entries = VecDeque::with_capacity(ring.len());
        let mut ring_bytes = 0;
        let mut previous = 0;
        for event in ring {
            let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq <= previous || seq > cursor {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("carried event seq {seq} is out of order for cursor {cursor}"),
                ));
            }
            previous = seq;
            let bytes = encoded_len(&event);
            ring_bytes += bytes;
            entries.push_back((seq, bytes, event));
        }
        Ok(Self {
            epoch,
            event_queue_bytes,
            state: Arc::new(Mutex::new(EventState {
                seq: cursor,
                ring: entries,
                ring_bytes,
                subscribers: Vec::new(),
                // Handover carries the replay ring but no older change history.
                composers: ComposerChanges {
                    floor: cursor.saturating_add(1),
                    ..ComposerChanges::default()
                },
            })),
        })
    }

    pub async fn cursor(&self) -> (String, u64) {
        let state = self.state.lock().await;
        (self.epoch.clone(), state.seq)
    }

    pub async fn subscribe(&self, since: Option<u64>) -> (Value, EventReceiver) {
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_ENTRIES);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let mut state = self.state.lock().await;
        let gap = since.is_some_and(|cursor| !cursor_is_replayable(&state, cursor));
        if let Some(cursor) = since.filter(|_| !gap) {
            for (_, _, event) in state.ring.iter().filter(|(seq, _, _)| *seq > cursor) {
                if !queue_event(&tx, &queued_bytes, event.clone(), self.event_queue_bytes) {
                    break;
                }
            }
        }
        state.subscribers.push(EventSubscriber {
            tx,
            queued_bytes: queued_bytes.clone(),
        });
        let mut ack = json!({
            "ok": true,
            "subscribed": true,
            "epoch": self.epoch,
            "seq": state.seq,
            "gap": gap,
            "composer_floor": state.composers.floor,
        });
        if let Some(proof) = since
            .filter(|_| gap)
            .and_then(|cursor| state.composers.gap(cursor, state.seq))
        {
            ack["composer_gap"] = proof;
        }
        drop(state);
        (ack, EventReceiver { rx, queued_bytes })
    }

    /// Reports one accepted frame-stream write without its payload.
    pub async fn emit_input_activity(
        &self,
        activity: InputActivity,
        enqueue: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        // Acquire the event slot before delivery. After enqueue there is no await at
        // which cancellation could discard the only evidence of accepted input.
        let mut state = self.state.lock().await;
        enqueue()?;
        self.emit_locked(
            &mut state,
            json!({
                "event": "input_activity",
                "terminal_id": activity.terminal_id,
                "host_terminal_id": activity.host_terminal_id,
                "attachment_id": activity.attachment_id,
                "kind": activity.kind,
                "bytes": activity.bytes,
                "interrupt": activity.interrupt,
                "submit": activity.submit,
                "effect": activity.effect,
                "edits": activity.edits,
            }),
        );
        Ok(())
    }

    /// The host assigns the connection ID. Never take it or the terminal ID
    /// from a write payload. Accept and publish under one lock, as for frame input.
    pub async fn emit_control_write(
        &self,
        connection_id: String,
        terminal_id: &str,
        host_terminal_id: &str,
        enqueue: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let mut state = self.state.lock().await;
        enqueue()?;
        self.emit_locked(
            &mut state,
            json!({
                "event": "control_write",
                "terminal_id": terminal_id,
                "host_terminal_id": host_terminal_id,
                "connection_id": connection_id,
            }),
        );
        Ok(())
    }

    #[cfg(any(feature = "vt-engine", test))]
    pub async fn emit_terminal_exited(
        &self,
        terminal_id: String,
        host_terminal_id: String,
        exit_code: Option<u32>,
    ) {
        self.emit(json!({
            "event": "terminal_exited",
            "terminal_id": terminal_id,
            "host_terminal_id": host_terminal_id,
            "exit_code": exit_code,
        }))
        .await;
    }

    /// Reports an upgrade attempt that rolled back in process (Decision 13).
    #[cfg(all(unix, feature = "vt-engine"))]
    pub async fn emit_host_upgrade_failed(&self, attempt_id: String, reason: &str) {
        self.emit(json!({
            "event": "host_upgrade_failed",
            "attempt_id": attempt_id,
            "reason": reason,
        }))
        .await;
    }

    /// The cursor and ring a host upgrade carries. Blocking: the capture
    /// calls it on its own thread while holding `inner`.
    #[cfg(all(unix, feature = "vt-engine"))]
    pub fn carried(&self) -> super::handover::CarriedEvents {
        let state = self.state.blocking_lock();
        super::handover::CarriedEvents {
            cursor: state.seq,
            ring: state
                .ring
                .iter()
                .map(|(_, _, event)| event.clone())
                .collect(),
        }
    }

    #[cfg(any(feature = "vt-engine", test))]
    async fn emit(&self, event: Value) {
        let mut state = self.state.lock().await;
        self.emit_locked(&mut state, event);
    }

    fn emit_locked(&self, state: &mut EventState, mut event: Value) {
        state.seq = state.seq.saturating_add(1);
        let seq = state.seq;
        state.composers.observe(seq, &event);
        if let Some(object) = event.as_object_mut() {
            object.insert("epoch".into(), Value::String(self.epoch.clone()));
            object.insert("seq".into(), Value::from(seq));
        }
        let bytes = encoded_len(&event);
        state.ring.push_back((seq, bytes, event.clone()));
        state.ring_bytes += bytes;
        while state.ring.len() > EVENT_QUEUE_ENTRIES || state.ring_bytes > self.event_queue_bytes {
            if let Some((_, removed, _)) = state.ring.pop_front() {
                state.ring_bytes = state.ring_bytes.saturating_sub(removed);
            }
        }
        state.subscribers.retain(|subscriber| {
            queue_event(
                &subscriber.tx,
                &subscriber.queued_bytes,
                event.clone(),
                self.event_queue_bytes,
            )
        });
    }
}

fn cursor_is_replayable(state: &EventState, cursor: u64) -> bool {
    if cursor > state.seq {
        return false;
    }
    if cursor == state.seq {
        return true;
    }
    state
        .ring
        .front()
        .is_some_and(|(oldest, _, _)| cursor.saturating_add(1) >= *oldest)
}

fn queue_event(
    tx: &mpsc::Sender<Value>,
    queued_bytes: &AtomicUsize,
    event: Value,
    cap: usize,
) -> bool {
    backpressure::queue_event(tx, queued_bytes, event, cap, encoded_len)
}

fn encoded_len(value: &Value) -> usize {
    value.to_string().len() + 1
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
