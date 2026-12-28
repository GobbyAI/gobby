//! One bounded sender per socket and one host-frame pump per proxied attachment.

use std::sync::{Arc, Mutex, Weak};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSender};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::lifecycle::wire_id;
use super::{AttachFailure, FrameStream, HostFrame, Locator, TerminalLease, locked};
use crate::frames::{FrameError, RenderEncoding, ServerMessage};
use crate::host::CONNECT_RETRY;
use crate::leases::Attachment;
use crate::repository::Terminal;
use crate::turn_observer::TerminalTurnObserver;
use crate::ws_protocol::{
    QueueKind, QueueOverflow, SendQueue, TERMINAL_WS_FRAME_SEND_TIMEOUT,
    TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT, emit_proxied_event,
};

/// Cancels its task when dropped.
pub(super) struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    pub fn new(task: JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    /// Cancel the task and wait until everything it owned is dropped.
    pub async fn stop(mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = task.await;
        }
    }

    /// Let the task run to its end.
    pub fn release(mut self) {
        self.0.take();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

struct Queued {
    raw: String,
    /// Dropped unsent when the relay closes first.
    done: Option<oneshot::Sender<()>>,
    /// The attachment of a host output frame, which the turn observer sees.
    output: Option<Attachment>,
    gap_before_output: bool,
}

struct Queues {
    lifecycle: SendQueue<Queued>,
    frames: SendQueue<Queued>,
    closed: bool,
}

struct Shared {
    queues: Mutex<Queues>,
    work: Notify,
    sender: Arc<dyn WsSender>,
}

/// One socket's outbound queues. Lifecycle messages go before frames, and one
/// message at a time is with the transport.
pub(super) struct Relay {
    shared: Arc<Shared>,
    task: AbortOnDrop,
}

impl Relay {
    pub fn start(
        lease: &Arc<TerminalLease>,
        connection: WsConnectionId,
        sender: Arc<dyn WsSender>,
        observer: Option<Arc<dyn TerminalTurnObserver>>,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            queues: Mutex::new(Queues {
                lifecycle: SendQueue::new(QueueKind::Lifecycle),
                frames: SendQueue::new(QueueKind::Frame),
                closed: false,
            }),
            work: Notify::new(),
            sender,
        });
        let lease = Arc::downgrade(lease);
        let sending = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            let reason = sending.run(observer).await;
            if let Some(lease) = lease.upgrade() {
                lease.fail_relay(connection, reason).await;
            }
        });
        Arc::new(Self {
            shared,
            task: AbortOnDrop::new(task),
        })
    }

    pub fn sender(&self) -> &Arc<dyn WsSender> {
        &self.shared.sender
    }

    /// Queue a lifecycle message. The receipt completes after its socket write.
    pub fn push_lifecycle(&self, event: &Value) -> Result<oneshot::Receiver<()>, QueueOverflow> {
        let (done, receipt) = oneshot::channel();
        let queued = Queued {
            raw: event.to_string(),
            done: Some(done),
            output: None,
            gap_before_output: false,
        };
        self.shared.push(QueueKind::Lifecycle, queued)?;
        Ok(receipt)
    }

    /// Refuse further messages and drop the queued ones. False when already closed.
    pub fn close(&self) -> bool {
        let mut queues = locked(&self.shared.queues);
        if queues.closed {
            return false;
        }
        queues.closed = true;
        while queues.lifecycle.pop().is_some() {}
        while queues.frames.pop().is_some() {}
        true
    }

    pub fn abort(&self) {
        if let Some(task) = &self.task.0 {
            task.abort();
        }
    }
}

impl Shared {
    fn push(&self, kind: QueueKind, queued: Queued) -> Result<(), QueueOverflow> {
        let mut queues = locked(&self.queues);
        if queues.closed {
            return Err(QueueOverflow(kind));
        }
        let size = queued.raw.len();
        match kind {
            QueueKind::Lifecycle => queues.lifecycle.push(queued, size)?,
            QueueKind::Frame => queues.frames.push(queued, size)?,
        }
        drop(queues);
        self.work.notify_one();
        Ok(())
    }

    /// Send until the socket fails, and name the failure.
    async fn run(&self, observer: Option<Arc<dyn TerminalTurnObserver>>) -> &'static str {
        loop {
            let next = {
                let mut queues = locked(&self.queues);
                match queues.lifecycle.pop() {
                    Some(queued) => Some((
                        queued,
                        TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT,
                        "reserve_overflow",
                    )),
                    None => queues
                        .frames
                        .pop()
                        .map(|queued| (queued, TERMINAL_WS_FRAME_SEND_TIMEOUT, "proxy_lag")),
                }
            };
            let Some((queued, limit, late)) = next else {
                self.work.notified().await;
                continue;
            };
            let frame = WsFrame::Text(queued.raw);
            if let (Some(observer), Some(origin)) = (&observer, queued.output) {
                if queued.gap_before_output {
                    observer.output_gap(origin.terminal_id, origin.id);
                }
                observer.output_frame(origin.terminal_id, origin.id, &frame);
            }
            match timeout(limit, self.sender.send(frame)).await {
                Ok(Ok(())) => {
                    if let Some(done) = queued.done {
                        let _ = done.send(());
                    }
                }
                Ok(Err(_)) => return "ws_close",
                Err(_) => return late,
            }
        }
    }
}

/// A proxied attachment's host side.
pub(super) struct Proxied {
    pub token: Attachment,
    pub terminal: Terminal,
    pub encoding: RenderEncoding,
    pub locator: Locator,
}

enum End {
    /// Finalize the attachment with this reason.
    Finalize(&'static str),
    /// The host stream was lost. An upgraded host may take it up again.
    Lost,
    /// Another path already finalized the attachment.
    Settled,
}

/// Relay host frames until the attachment ends. The attachment is finalized in the
/// registry before its stream is dropped.
pub(super) async fn pump(
    lease: Weak<TerminalLease>,
    connection: WsConnectionId,
    relay: Arc<Relay>,
    mut proxied: Proxied,
    mut stream: Box<dyn FrameStream>,
) {
    let link = Link {
        lease,
        connection,
        relay: Arc::clone(&relay.shared),
        token: proxied.token,
    };
    drop(relay);
    let mut output_gap = false;
    let reason = loop {
        let end = match link.history(&proxied).await {
            Ok(()) => {
                link.relay_frames(proxied.encoding, &mut stream, &mut output_gap)
                    .await
            }
            Err(end) => end,
        };
        match end {
            End::Finalize(reason) => break reason,
            End::Settled => return,
            End::Lost => match link.reopen(&mut proxied).await {
                Some(reopened) => {
                    output_gap = true;
                    if let Some(lease) = link.lease.upgrade() {
                        let theme_supported = proxied
                            .locator
                            .capabilities
                            .iter()
                            .any(|cap| cap == super::attach::THEME_CAPABILITY);
                        super::sizing::restore_frame(
                            &lease,
                            connection,
                            proxied.token,
                            reopened.control(),
                            theme_supported,
                        )
                        .await;
                    }
                    stream = reopened;
                }
                None => break "proxy_frame_eof",
            },
        }
    };
    if let Some(lease) = link.lease.upgrade() {
        lease
            .finalize_proxied(connection, proxied.token.id, reason, Some(stream))
            .await;
    }
}

struct Link {
    lease: Weak<TerminalLease>,
    connection: WsConnectionId,
    relay: Arc<Shared>,
    token: Attachment,
}

impl Link {
    /// Send the history that a native ANSI attachment never gets from the host. A
    /// viewer treats it as the start of the attachment, so a host that cannot answer
    /// still yields one, marked unavailable.
    async fn history(&self, proxied: &Proxied) -> Result<(), End> {
        if proxied.encoding != RenderEncoding::TerminalAnsi {
            return Ok(());
        }
        let effects = Arc::clone(self.lease.upgrade().ok_or(End::Settled)?.effects());
        let mut event = json!({
            "type": "terminal_attach_history",
            "terminal_id": self.token.terminal_id,
            "attachment_id": wire_id(self.token.id),
            "text": "",
            "truncated": false,
            "dropped_bytes": 0,
            "total_bytes": 0,
        });
        match effects.history(&proxied.terminal).await {
            Ok(snapshot) => {
                event["text"] = json!(snapshot.text);
                event["truncated"] = json!(snapshot.truncated);
                event["dropped_bytes"] = json!(snapshot.dropped_bytes);
                event["total_bytes"] = json!(snapshot.total_bytes);
            }
            Err(_) => event["unavailable"] = json!(true),
        }
        self.emit(&event, None).await
    }

    async fn relay_frames(
        &self,
        encoding: RenderEncoding,
        stream: &mut Box<dyn FrameStream>,
        output_gap: &mut bool,
    ) -> End {
        loop {
            let frame = match stream.recv().await {
                Ok(frame) => frame,
                Err(FrameError::Lag) => return End::Finalize("proxy_lag"),
                Err(_) => return End::Lost,
            };
            if matches!(
                frame.message,
                ServerMessage::Error { .. } | ServerMessage::TerminalExited { .. }
            ) {
                return End::Finalize("host_loss");
            }
            let Some((event, output)) = self.event(encoding, frame) else {
                continue;
            };
            if let Err(end) = self.emit(&event, output.then_some(&mut *output_gap)).await {
                return end;
            }
        }
    }

    /// The wire event of a host frame, and whether it is terminal output.
    fn event(&self, encoding: RenderEncoding, frame: HostFrame) -> Option<(Value, bool)> {
        let mut event = match (frame.message, encoding) {
            (
                ServerMessage::Terminal(_) | ServerMessage::Frame(_),
                RenderEncoding::SemanticFrame,
            ) => json!({
                "type": "terminal_frame",
                "encoding": "bincode-b64",
                "payload": STANDARD.encode(&frame.raw),
            }),
            (ServerMessage::Terminal(output), RenderEncoding::TerminalAnsi) => json!({
                "type": "terminal_output",
                "data": String::from_utf8_lossy(&output.bytes),
            }),
            // Python sends empty output for a semantic frame on an ANSI attachment.
            (ServerMessage::Frame(_), RenderEncoding::TerminalAnsi) => json!({
                "type": "terminal_output",
                "data": "",
            }),
            (
                ServerMessage::AttachHistory {
                    text,
                    truncated,
                    dropped_bytes,
                    total_bytes,
                },
                _,
            ) => json!({
                "type": "terminal_attach_history",
                "text": text,
                "truncated": truncated,
                "dropped_bytes": dropped_bytes,
                "total_bytes": total_bytes,
            }),
            (
                ServerMessage::ScrollOffsetApplied {
                    applied_rows,
                    max_rows,
                },
                _,
            ) => json!({
                "type": "terminal_scroll_offset_applied",
                "applied_rows": applied_rows,
                "max_rows": max_rows,
            }),
            _ => return None,
        };
        event["terminal_id"] = json!(self.token.terminal_id);
        event["attachment_id"] = json!(wire_id(self.token.id));
        let output = event["type"] == "terminal_output" || event["type"] == "terminal_frame";
        Some((event, output))
    }

    /// Number `event` and queue it, in fragments when it is too large for one message.
    async fn emit(&self, event: &Value, output_gap: Option<&mut bool>) -> Result<(), End> {
        let lease = self.lease.upgrade().ok_or(End::Settled)?;
        let number = lease
            .registry()
            .next_message_seq(self.token)
            .await
            .map_err(|_| End::Finalize("message_seq_overflow"))?;
        let Ok(messages) = emit_proxied_event(event, number) else {
            // Preserve the wire drop. Carry the discontinuity on the next output in queue order.
            if let Some(gap) = output_gap {
                *gap = true;
            }
            return Ok(());
        };
        let gap_before = output_gap.map(std::mem::take);
        for (index, (_, raw)) in messages.into_iter().enumerate() {
            let queued = Queued {
                raw: String::from_utf8_lossy(&raw).into_owned(),
                done: None,
                output: gap_before.map(|_| self.token),
                gap_before_output: index == 0 && gap_before == Some(true),
            };
            if let Err(overflow) = self.relay.push(QueueKind::Frame, queued) {
                lease.fail_relay(self.connection, overflow.code()).await;
                return Err(End::Settled);
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// Open the terminal again after an in-place host upgrade. The upgraded host keeps
    /// its epoch, reports a later generation, and answers only once it has restored
    /// its terminals. Any other host ends the attachment.
    async fn reopen(&self, proxied: &mut Proxied) -> Option<Box<dyn FrameStream>> {
        let effects = Arc::clone(self.lease.upgrade()?.effects());
        let reopened = timeout(effects.reopen_window(), async {
            loop {
                match effects.locate(&proxied.terminal).await {
                    Ok(locator) if upgraded(&proxied.locator, &locator) => {
                        if let Ok(stream) = effects.open(&locator, proxied.encoding).await {
                            return Some((locator, stream));
                        }
                    }
                    // The old image can still answer while its replacement starts.
                    Ok(locator)
                        if locator.host_epoch == proxied.locator.host_epoch
                            && locator.generation.is_some()
                            && locator.generation == proxied.locator.generation => {}
                    Err(AttachFailure::HostNotReady | AttachFailure::HostUnavailable) => {}
                    _ => return None,
                }
                sleep(CONNECT_RETRY).await;
            }
        });
        let (locator, stream) = reopened.await.ok()??;
        proxied.locator = locator;
        Some(stream)
    }
}

fn upgraded(before: &Locator, now: &Locator) -> bool {
    before.host_epoch == now.host_epoch
        && matches!((before.generation, now.generation), (Some(before), Some(now)) if now > before)
}
