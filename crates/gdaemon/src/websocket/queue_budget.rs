use std::sync::OnceLock;

use gobby_core::family::ConfigEpoch;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

/// Maximum ingress payload per batch and default queued-byte budget.
/// The ingress limit matches gclient's aggregate assembly bound.
pub const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;

const OVERFLOW: &str = "Broadcast queue overflow";

pub(super) fn overflow_frame() -> CloseFrame {
    CloseFrame {
        code: CloseCode::Error,
        reason: Utf8Bytes::from_static(OVERFLOW),
    }
}

#[derive(Default)]
pub(super) struct QueueBudget(OnceLock<usize>);

impl QueueBudget {
    pub(super) fn configure(&self, config: &ConfigEpoch) {
        self.0.get_or_init(|| {
            config
                .active_values
                .get("websocket.broadcast_queue_max_bytes")
                .and_then(Value::as_u64)
                .and_then(|bytes| usize::try_from(bytes).ok())
                .filter(|&bytes| bytes > 0)
                .unwrap_or(MAX_QUEUED_BYTES)
        });
    }

    pub(super) fn limit(&self) -> usize {
        self.0.get().copied().unwrap_or(MAX_QUEUED_BYTES)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Overflow {
    bytes: usize,
    limit: usize,
}

impl Overflow {
    pub(super) fn new(bytes: usize, limit: usize) -> Self {
        Self { bytes, limit }
    }

    pub(super) fn log(&self) {
        tracing::warn!(
            target: "gobby.websocket",
            attempted_queue_bytes = self.bytes,
            limit_bytes = self.limit,
            "{OVERFLOW}"
        );
    }
}

pub(super) fn append_bytes(queued: usize, charge: usize, limit: usize) -> Result<usize, Overflow> {
    // One ingress-bounded item fits an empty queue. The budget bounds subsequent appends.
    let bytes = queued.saturating_add(charge);
    if queued != 0 && (bytes > limit || queued.checked_add(charge).is_none()) {
        return Err(Overflow::new(bytes, limit));
    }
    Ok(bytes)
}
