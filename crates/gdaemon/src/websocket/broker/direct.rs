//! Delivery to one connection named by its ID rather than by its registration.

use std::sync::Arc;

use gobby_core::family::websocket::WsFrame;
use tokio::sync::oneshot;

use super::{
    Batch, BroadcastBroker, ConnectionId, Frame, MAX_QUEUED_BYTES, Overflow, Retirement, retire,
};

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
        if bytes > MAX_QUEUED_BYTES {
            retire(
                &mut self.entries(),
                id,
                Retirement::Overflow(Overflow::new(bytes, MAX_QUEUED_BYTES)),
            );
            return None;
        }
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
        if let Err((reason, _)) = link.push(Batch { frames, bytes }, Some(completion)) {
            retire(&mut entries, id, reason);
            return None;
        }
        Some(receipt)
    }
}
