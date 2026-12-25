use tokio::sync::{Mutex, oneshot};

use super::{ComposerLedger, ComposerRead, HostEvent, Subscription};
use crate::write::{Kind, Origin, Step};

pub(super) struct PendingWrite {
    terminal_id: String,
    receipt: oneshot::Receiver<Step>,
    applied: oneshot::Sender<bool>,
}

impl ComposerLedger {
    /// A verified write uses a fresh connection for one control operation. Its unique host
    /// writer ID lets the reader join that operation's reply with its ordered stream event.
    #[cfg(unix)]
    pub(crate) fn expect_verified_write(
        &mut self,
        epoch: &str,
        terminal_id: &str,
        writer: &str,
    ) -> Option<(oneshot::Sender<Step>, oneshot::Receiver<bool>)> {
        self.verified_writes
            .retain(|_, pending| !pending.applied.is_closed());
        if !matches!(self.subscription, Subscription::Live)
            || self
                .host_cursor()
                .is_none_or(|(current, _)| current != epoch)
            || !self.terminals.contains_key(terminal_id)
            || self.verified_writes.contains_key(writer)
        {
            return None;
        }
        let (send, receipt) = oneshot::channel();
        let (applied, wait) = oneshot::channel();
        self.verified_writes.insert(
            writer.into(),
            PendingWrite {
                terminal_id: terminal_id.into(),
                receipt,
                applied,
            },
        );
        Some((send, wait))
    }

    /// Process a received event in host order. No receipt, a cancelled writer, or a replayed
    /// write takes the same conservative path as a foreign control write.
    pub async fn observe_received_event(
        ledger: &Mutex<Self>,
        epoch: &str,
        seq: u64,
        event: HostEvent<'_>,
        received_at: f64,
    ) {
        if let HostEvent::ControlWrite {
            terminal_id,
            connection_id,
        } = event
        {
            let pending = ledger.lock().await.verified_writes.remove(connection_id);
            let Some(pending) = pending else {
                ledger
                    .lock()
                    .await
                    .observe_host_event(epoch, seq, event, None, received_at);
                return;
            };
            let PendingWrite {
                terminal_id: expected,
                receipt,
                applied,
            } = pending;
            let receipt = if expected == terminal_id {
                receipt.await.ok()
            } else {
                None
            };
            let mut ledger = ledger.lock().await;
            let confirmed = !applied.is_closed()
                && matches!(ledger.subscription, Subscription::Live)
                && ledger.host_cursor().is_some_and(|(current, cursor)| {
                    current == epoch && cursor.checked_add(1) == Some(seq)
                });
            if let Some(step) = receipt.filter(|step| {
                confirmed && accepts_receipt(ledger.read_for_delivery(terminal_id), step)
            }) {
                ledger.observe_write(terminal_id, Origin::Daemon, &step, true, received_at);
                if step.kind == Kind::Key && step.payload == "enter" {
                    ledger.record_submit(terminal_id, false);
                }
                ledger.observe_host_event(epoch, seq, event, Some(connection_id), received_at);
                let _ = applied.send(true);
                return;
            }
            ledger.observe_host_event(epoch, seq, event, None, received_at);
            let _ = applied.send(false);
            return;
        }
        ledger
            .lock()
            .await
            .observe_host_event(epoch, seq, event, None, received_at);
    }

    #[cfg(unix)]
    pub(crate) fn forget_verified_write(&mut self, writer: &str) {
        self.verified_writes.remove(writer);
    }
}

fn accepts_receipt(state: ComposerRead, step: &Step) -> bool {
    match (step.kind, state) {
        (Kind::Text, ComposerRead::Empty) => true,
        (
            Kind::Key,
            ComposerRead::Held {
                unsubmitted: true, ..
            },
        ) => step.payload == "enter",
        _ => false,
    }
}
