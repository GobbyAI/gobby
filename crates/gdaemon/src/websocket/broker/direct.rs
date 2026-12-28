//! Delivery to one connection named by its ID rather than by its registration.

use std::sync::Arc;

use gobby_core::family::websocket::WsFrame;
use tokio::sync::oneshot;

use super::{Batch, BroadcastBroker, ConnectionId, Frame, Retirement, retire};

impl BroadcastBroker {
    /// Queues `frames` as one batch, in order, for the connection `id` names. The
    /// receipt resolves once every frame is written, and fails when the connection
    /// retires first. `None` means nothing was queued: the connection is gone, or
    /// the batch did not fit and retired it.
    pub(crate) fn send_to(
        &self,
        id: ConnectionId,
        frames: Vec<WsFrame>,
    ) -> Option<oneshot::Receiver<()>> {
        let bytes = frames
            .iter()
            .map(|frame| match frame {
                WsFrame::Text(text) => text.len(),
                WsFrame::Binary(bytes) => bytes.len(),
            })
            .sum();
        let frames: Arc<[Frame]> = frames
            .into_iter()
            .map(|frame| match frame {
                WsFrame::Text(text) => Frame::Text(text.into()),
                WsFrame::Binary(bytes) => Frame::Binary(bytes.into()),
            })
            .collect();
        let (completion, receipt) = oneshot::channel();
        let mut entries = self.entries();
        let link = &entries.get(&id)?.link;
        // `push` refuses a batch larger than the whole queue.
        let queued = link.push(Batch { frames, bytes }, Some(completion));
        if queued.is_err() {
            retire(&mut entries, id, Retirement::Overflow);
            return None;
        }
        Some(receipt)
    }
}
