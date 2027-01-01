//! Restamps the Python worker's terminal and workspace events with the native lease's epoch
//! and sequence, while gdaemon serves the terminal WebSocket family beside Python's host.
//!
//! A fragmented event is rebuilt first, stamped once, and split again. An event that is lost
//! after it was announced closes the sockets that would have received it, so their clients
//! read a fresh roster. A malformed frame is dropped and closes nothing.
//!
//! A workspace snapshot takes the lease's stamp from before the worker saw its request, so
//! every event its rows lack is newer than it. An event the rows already hold may be newer
//! too; applying it again leads to the same rows.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Instant;

use gobby_terminals::ws::{TerminalHandle, TerminalLease};
use gobby_terminals::ws_protocol::{
    FragmentAssembler, FragmentError, FragmentLimits, TERMINAL_LIST_MAX_ENCODED_BYTES,
    TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES, TERMINAL_WS_FRAGMENT_MAX_SOCKET_REASSEMBLY_BYTES,
    TERMINAL_WS_FRAGMENT_REASSEMBLY_TIMEOUT, decode_message, fragment_event,
};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::super::broker::Batch;
use super::{NativeWs, Op, RESTART, Refusal};

/// Events one worker binding may have half received. One more drops the oldest.
const MAX_OPEN_SETS: usize = 16;
/// Fragments one event may arrive in.
const MAX_FRAGMENTS_PER_SET: u64 = 32;

const FRAGMENT: &str = "terminal_ws_fragment";
const TERMINAL_EVENT: &str = "terminal_event";
const WORKSPACE_EVENT: &str = "workspace_event";
const WORKSPACE_ATTACH: &str = "workspace_attach";
/// Both a request and the reply to either workspace read.
const WORKSPACE_SNAPSHOT: &str = "workspace_snapshot";
const WORKSPACE_ERROR: &str = "workspace_error";

const NO_LEASE: &str = "no terminal lease";
const LEASE_CHANGED: &str = "terminal lease changed";
const OPEN_SETS: &str = "open set limit";
const FRAGMENTS: &str = "fragment count limit";
const EVENT_BYTES: &str = "event byte limit";
const TOTAL_BYTES: &str = "total byte limit";
const AGE: &str = "age limit";

/// Whether an operation routed by `filter` carries an event the native lease stamps.
pub(in crate::websocket) fn stamps(filter: &Value) -> bool {
    matches!(
        filter["type"].as_str(),
        Some(TERMINAL_EVENT | WORKSPACE_EVENT)
    )
}

/// A complete event that waits for its stamp.
pub(in crate::websocket) struct Rebuilt {
    filter: Value,
    event: Value,
    /// The lease its first fragment arrived under; none for an event that came whole.
    lease: Option<Weak<TerminalLease>>,
}

/// A valid event that no subscriber will receive.
#[derive(Debug, PartialEq)]
pub(in crate::websocket) struct Lost {
    filter: Value,
    reason: &'static str,
    fragments: u64,
}

struct Set {
    terminal_id: String,
    attachment_id: String,
    message_seq: u64,
    filter: Value,
    lease: Weak<TerminalLease>,
    fragments: u64,
    deadline: Instant,
    assembler: FragmentAssembler,
}

impl Set {
    fn lost(self, reason: &'static str) -> Op {
        Op::Lost(Lost {
            filter: self.filter,
            reason,
            fragments: self.fragments,
        })
    }

    fn dropped(self, reason: &'static str) {
        tracing::warn!(
            reason,
            fragments = self.fragments,
            "Terminal event fragments dropped"
        );
    }
}

/// The half-received events of one worker binding, oldest first.
#[derive(Default)]
pub(super) struct Sets {
    open: Vec<Set>,
    /// Whether a task already waits for the oldest set's deadline.
    aging: bool,
}

impl Sets {
    fn held(&self) -> usize {
        self.open.iter().map(|set| set.assembler.held_bytes()).sum()
    }

    /// Ends every set that did not start under `lease`.
    fn keep_lease(&mut self, lease: Option<&Weak<TerminalLease>>, out: &mut Vec<Op>) {
        let changed = |set: &mut Set| !lease.is_some_and(|lease| set.lease.ptr_eq(lease));
        out.extend(
            self.open
                .extract_if(.., changed)
                .map(|set| set.lost(LEASE_CHANGED)),
        );
    }

    /// Ends every set whose deadline has passed at `now`.
    fn expire(&mut self, now: Instant) -> Vec<Op> {
        self.open
            .extract_if(.., |set| set.deadline <= now)
            .map(|set| set.lost(AGE))
            .collect()
    }

    /// Takes one frame of an operation and adds what it completes or loses to `out`.
    fn accept(
        &mut self,
        filter: &Value,
        frame: &str,
        lease: Option<&Weak<TerminalLease>>,
        now: Instant,
        out: &mut Vec<Op>,
    ) {
        let Ok(frame) = decode_message(frame.as_bytes()) else {
            return refused("malformed frame");
        };
        if frame["type"] == FRAGMENT {
            self.fragment(filter, &frame, lease, now, out);
        } else if carries(filter, &frame) {
            out.push(Op::Stamp(Rebuilt {
                filter: filter.clone(),
                event: frame,
                lease: None,
            }));
        } else {
            refused("frame does not match its route");
        }
    }

    fn fragment(
        &mut self,
        filter: &Value,
        frame: &Value,
        lease: Option<&Weak<TerminalLease>>,
        now: Instant,
        out: &mut Vec<Op>,
    ) {
        let (Some(terminal_id), Some(attachment_id), Some(message_seq), Some(index), Some(payload)) = (
            frame["terminal_id"].as_str(),
            frame["attachment_id"].as_str(),
            frame["message_seq"].as_u64(),
            frame["fragment_index"].as_u64(),
            frame["payload"].as_str(),
        ) else {
            return refused("malformed fragment");
        };
        let open = self.open.iter().position(|set| {
            set.message_seq == message_seq
                && set.terminal_id == terminal_id
                && set.attachment_id == attachment_id
        });
        // Only workspace events are split, and their route names the workspace.
        let routed = filter["type"] == WORKSPACE_EVENT
            && frame["event"] == WORKSPACE_EVENT
            && filter["workspace_id"] == terminal_id
            && terminal_id == attachment_id;
        let at = match open {
            Some(at)
                if !routed
                    || self.open[at].filter != *filter
                    || self.open[at].fragments != index =>
            {
                return self.open.remove(at).dropped("fragment out of place");
            }
            Some(at) => at,
            None if !routed => return refused("fragment does not match its route"),
            // The rest of a set that has ended.
            None if index != 0 => return,
            None => {
                let Some(lease) = lease else {
                    return out.push(Op::Lost(Lost {
                        filter: filter.clone(),
                        reason: NO_LEASE,
                        fragments: 1,
                    }));
                };
                if self.open.len() >= MAX_OPEN_SETS {
                    out.push(self.open.remove(0).lost(OPEN_SETS));
                }
                self.open.push(Set {
                    terminal_id: terminal_id.to_owned(),
                    attachment_id: attachment_id.to_owned(),
                    message_seq,
                    filter: filter.clone(),
                    lease: lease.clone(),
                    fragments: 0,
                    deadline: now + TERMINAL_WS_FRAGMENT_REASSEMBLY_TIMEOUT,
                    assembler: FragmentAssembler::new(FragmentLimits::default()),
                });
                self.open.len() - 1
            }
        };
        // Every limit is checked before the fragment is stored.
        if self.open[at].fragments >= MAX_FRAGMENTS_PER_SET {
            return out.push(self.open.remove(at).lost(FRAGMENTS));
        }
        let padding = payload.bytes().rev().take_while(|byte| *byte == b'=');
        let bytes = (payload.len() / 4 * 3).saturating_sub(padding.count());
        if self.open[at].assembler.held_bytes() + bytes > TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES
        {
            return out.push(self.open.remove(at).lost(EVENT_BYTES));
        }
        let mut at = at;
        while self.held() + bytes > TERMINAL_WS_FRAGMENT_MAX_SOCKET_REASSEMBLY_BYTES {
            out.push(self.open.remove(0).lost(TOTAL_BYTES));
            if at == 0 {
                return;
            }
            at -= 1;
        }
        let set = &mut self.open[at];
        set.fragments += 1;
        match set.assembler.push(frame, now) {
            Ok(None) => {}
            Ok(Some(event)) => {
                let set = self.open.remove(at);
                if carries(&set.filter, &event) {
                    out.push(Op::Stamp(Rebuilt {
                        filter: set.filter,
                        event,
                        lease: Some(set.lease),
                    }));
                } else {
                    set.dropped("rebuilt event does not match its route");
                }
            }
            Err(FragmentError::Sequence) => self.open.remove(at).dropped("invalid fragment"),
            Err(FragmentError::Timeout) => out.push(self.open.remove(at).lost(AGE)),
            Err(FragmentError::TooLarge | FragmentError::SocketBudget) => {
                out.push(self.open.remove(at).lost(EVENT_BYTES));
            }
        }
    }
}

fn refused(reason: &'static str) {
    tracing::warn!(reason, "Terminal event frame dropped");
}

/// Whether `event` has every text field its route names, its type included.
fn carries(filter: &Value, event: &Value) -> bool {
    filter.as_object().is_some_and(|route| {
        route
            .iter()
            .filter(|(_, value)| value.is_string())
            .all(|(key, value)| event.get(key) == Some(value))
    })
}

/// The frames of a stamped event, or none when the stamp took it over a limit.
fn split(event: &Value) -> Option<Batch> {
    let raw = event.to_string();
    if raw.len() <= TERMINAL_LIST_MAX_ENCODED_BYTES || event["type"] != WORKSPACE_EVENT {
        return Batch::text(raw.into()).ok();
    }
    let workspace = event["workspace_id"].as_str()?;
    let frames = fragment_event(
        WORKSPACE_EVENT,
        workspace,
        workspace,
        event["seq"].as_u64()?,
        raw.as_bytes(),
    )
    .ok()?;
    Batch::new(frames.iter().map(Value::to_string).collect()).ok()
}

/// Rebuilds the events of one worker binding, outside the transport's state lock.
#[derive(Clone)]
pub(in crate::websocket) struct Restamper {
    native: NativeWs,
    generation: String,
    terminal: Arc<TerminalHandle>,
    sets: Arc<Mutex<Sets>>,
}

impl Restamper {
    fn sets(&self) -> MutexGuard<'_, Sets> {
        self.sets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Turns one operation's frames into the operations that deliver or lose their events.
    /// Must run inside the runtime, whose timer ends a set that never completes.
    pub(in crate::websocket) fn stage(&self, filter: &Value, frames: &[String], out: &mut Vec<Op>) {
        let lease = self.terminal.current().map(|lease| Arc::downgrade(&lease));
        let mut sets = self.sets();
        sets.keep_lease(lease.as_ref(), out);
        for frame in frames {
            sets.accept(filter, frame, lease.as_ref(), Instant::now(), out);
        }
        if !sets.open.is_empty() && !sets.aging {
            sets.aging = true;
            tokio::spawn(self.clone().age());
        }
    }

    /// Ends each set at its deadline, until none is open.
    async fn age(self) {
        loop {
            let deadline = {
                let mut sets = self.sets();
                let Some(oldest) = sets.open.first() else {
                    sets.aging = false;
                    return;
                };
                oldest.deadline
            };
            tokio::time::sleep_until(deadline.into()).await;
            let expired = self.sets().expire(Instant::now());
            self.native.lose(&self.generation, expired);
        }
    }
}

/// One socket's workspace reads that the worker has not answered: request ID and the lease's
/// stamp from before the worker saw the request.
#[derive(Default)]
pub(super) struct WorkspaceReads(VecDeque<(Value, Value)>);

impl WorkspaceReads {
    /// Takes the stamp of an answered read. The worker answers one socket's workspace
    /// requests in order, so an older read still open here never gets an answer.
    fn answered(&mut self, request_id: &Value) -> Option<Value> {
        let index = self.0.iter().position(|(id, _)| id == request_id)?;
        self.0.drain(..=index).next_back().map(|(_, stamp)| stamp)
    }
}

impl NativeWs {
    /// Restamps Python's terminal and workspace events with the lease `terminal` holds.
    pub(crate) fn with_terminal(mut self, terminal: Option<Arc<TerminalHandle>>) -> Self {
        self.terminal = terminal;
        self
    }

    /// Whether the terminal family is served here and has no lease. A socket admitted now
    /// could read no roster and would miss every event until the next lease.
    pub(super) fn lease_gap(&self) -> bool {
        self.terminal
            .as_ref()
            .is_some_and(|terminal| terminal.current().is_none())
    }

    /// The restamper of `generation`, or none when this daemon restamps nothing. A stale proof
    /// or generation is refused here, so none of its events is ever staged unstamped.
    pub(in crate::websocket) fn restamper(
        &self,
        token: &str,
        generation: &str,
    ) -> Result<Option<Restamper>, Refusal> {
        let Some(terminal) = self.terminal.clone() else {
            return Ok(None);
        };
        let state = self.lock_state();
        if !self.authorizes(token) {
            return Err(Refusal::Proof);
        }
        let Some(binding) = state
            .binding
            .as_ref()
            .filter(|binding| binding.generation == generation)
        else {
            return Err(Refusal::Stale);
        };
        Ok(Some(Restamper {
            native: self.clone(),
            generation: generation.to_owned(),
            terminal,
            sets: Arc::clone(&binding.sets),
        }))
    }

    /// Stamps and queues one event. The caller holds the state lock.
    pub(super) fn stamp(&self, rebuilt: Rebuilt) {
        let Rebuilt {
            filter,
            event,
            lease: first,
        } = rebuilt;
        let current = self.terminal.as_ref().and_then(|handle| handle.current());
        let reason = match current {
            None => NO_LEASE,
            Some(lease)
                if first
                    .as_ref()
                    .is_some_and(|first| !first.ptr_eq(&Arc::downgrade(&lease))) =>
            {
                LEASE_CHANGED
            }
            Some(lease) => {
                let queued = lease.publish(event, |event| {
                    split(&event).map(|batch| self.inner.broker.publish(&filter, &batch))
                });
                if queued.is_some() {
                    return;
                }
                EVENT_BYTES
            }
        };
        self.resync(&Lost {
            filter,
            reason,
            fragments: 0,
        });
    }

    /// Closes the sockets a lost event was meant for. The caller holds the state lock.
    pub(super) fn resync(&self, lost: &Lost) {
        let subscribers =
            self.inner
                .broker
                .retire_matching(&lost.filter, CloseCode::Restart, RESTART);
        tracing::warn!(
            reason = lost.reason,
            fragments = lost.fragments,
            subscribers,
            "Terminal event lost; its subscribers must reconnect"
        );
    }

    /// Keeps the lease's stamp for a workspace read that is about to go to the worker.
    pub(super) fn note_read(&self, reads: &mut WorkspaceReads, frame: &str) {
        let Some(terminal) = &self.terminal else {
            return;
        };
        if ![WORKSPACE_ATTACH, WORKSPACE_SNAPSHOT]
            .iter()
            .any(|kind| frame.contains(kind))
        {
            return;
        }
        let Ok(request) = serde_json::from_str::<Value>(frame) else {
            return;
        };
        if request["type"] == WORKSPACE_ATTACH || request["type"] == WORKSPACE_SNAPSHOT {
            let stamp = terminal
                .current()
                .map_or(Value::Null, |lease| lease.inventory_snapshot());
            reads.0.push_back((request["request_id"].clone(), stamp));
        }
    }

    /// The worker's frame, with the stamp of its request when it is a workspace snapshot.
    /// None when the snapshot has no request under the current lease: its client could never
    /// tell which events are newer and must reconnect.
    pub(super) fn stamp_reply(
        &self,
        reads: &mut WorkspaceReads,
        frame: Utf8Bytes,
    ) -> Option<Utf8Bytes> {
        let Some(terminal) = &self.terminal else {
            return Some(frame);
        };
        if !frame.contains(WORKSPACE_SNAPSHOT) && !frame.contains(WORKSPACE_ERROR) {
            return Some(frame);
        }
        let Ok(mut reply) = serde_json::from_str::<Value>(&frame) else {
            return Some(frame);
        };
        let snapshot = reply["type"] == WORKSPACE_SNAPSHOT;
        if !snapshot && reply["type"] != WORKSPACE_ERROR {
            return Some(frame);
        }
        let stamp = reads.answered(&reply["request_id"]);
        if !snapshot {
            return Some(frame);
        }
        let current = terminal.current().map(|lease| lease.inventory_snapshot());
        match (stamp, current) {
            (Some(stamp), Some(current)) if stamp["daemon_epoch"] == current["daemon_epoch"] => {
                reply["snapshot"] = stamp;
                Some(reply.to_string().into())
            }
            _ => {
                tracing::warn!("Workspace snapshot outlived its lease; its client must reconnect");
                None
            }
        }
    }

    /// Applies the losses of `generation` while it is current.
    fn lose(&self, generation: &str, losses: Vec<Op>) {
        let state = self.lock_state();
        if state
            .binding
            .as_ref()
            .is_none_or(|binding| binding.generation != generation)
        {
            return;
        }
        for loss in &losses {
            if let Op::Lost(lost) = loss {
                self.resync(lost);
            }
        }
    }
}

#[cfg(test)]
#[path = "restamp/tests.rs"]
mod tests;
