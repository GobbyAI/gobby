//! The frame publisher a family uses to broadcast to WebSocket subscribers.

use super::websocket::WsConnectionId;

/// Broadcasts frames to the subscribers whose subscriptions select `filter`.
pub trait FramePublisher: Send + Sync {
    /// Queues `frames` for every subscriber that `filter`, the original message, selects.
    fn publish_frames(
        &self,
        filter: &serde_json::Value,
        frames: Vec<String>,
    ) -> Result<(), PublishRefused>;

    /// Adds server-side subscriptions to one active connection.
    fn subscribe(
        &self,
        _connection: WsConnectionId,
        _events: Vec<String>,
    ) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// The publisher could not accept the frames, for example because the batch is too large
/// or no broker is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishRefused;
