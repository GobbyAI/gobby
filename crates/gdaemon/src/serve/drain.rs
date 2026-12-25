//! The unread body of an early response: discarded beside its connection so the next
//! request on it is still read.
//!
//! A handler that answers without reading its request body (a refusal, a gate, a proxied
//! backend that answered early) drops the body. hyper then polls it once and closes the
//! read side, and a body arriving after that close resets the connection before the
//! client reads the answer. [`DrainOnDrop`] hands such a body to its connection instead,
//! where [`discard`] reads it to its end, frame by frame, keeping nothing.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use serde_json::{Map, Value};
use tokio::sync::mpsc::Sender;

use crate::auth_family::body::AUTH_JSON_BODY_LIMIT;

/// The configuration key bounding one drain, in milliseconds.
const BODY_DRAIN_KEY: &str = "http_body_drain_timeout_ms";
/// The bound when the key is absent or unreadable.
pub(crate) const DEFAULT_BODY_DRAIN: Duration = Duration::from_millis(1000);
/// The largest bound the key may set.
const MAX_BODY_DRAIN_MS: u64 = 2000;

/// The drain bound from the active configuration values: the key's milliseconds clamped
/// into `1..=2000`, or the default when it is absent or not an integer.
pub(crate) fn body_drain_from_values(values: &Map<String, Value>) -> Duration {
    match values.get(BODY_DRAIN_KEY) {
        Some(Value::Number(number)) => match (number.as_u64(), number.as_i64()) {
            (Some(ms), _) => Duration::from_millis(ms.clamp(1, MAX_BODY_DRAIN_MS)),
            (None, Some(_)) => Duration::from_millis(1),
            (None, None) => DEFAULT_BODY_DRAIN,
        },
        _ => DEFAULT_BODY_DRAIN,
    }
}

/// Whether a request's body is handed to its connection when dropped unread. A request
/// expecting `100-continue` is never wrapped, so no interim response follows a final one;
/// nor is a body already at its end, or one whose parsed length exceeds the drain's cap.
pub(super) fn drains(body: &Incoming, expects_continue: bool) -> bool {
    !expects_continue
        && !body.is_end_stream()
        && body
            .size_hint()
            .exact()
            .is_none_or(|length| length <= AUTH_JSON_BODY_LIMIT as u64)
}

/// A request body that, dropped before its end, is sent to its connection's drain.
pub(super) struct DrainOnDrop {
    inner: Option<Incoming>,
    ended: bool,
    drain: Sender<Incoming>,
}

impl DrainOnDrop {
    pub(super) fn new(inner: Incoming, drain: Sender<Incoming>) -> Self {
        Self {
            inner: Some(inner),
            ended: false,
            drain,
        }
    }
}

impl Body for DrainOnDrop {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = Pin::new(&mut *inner).poll_frame(cx);
        match &polled {
            Poll::Ready(None) | Poll::Ready(Some(Err(_))) => this.ended = true,
            Poll::Ready(Some(Ok(_))) => this.ended = inner.is_end_stream(),
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.ended || self.inner.as_ref().is_none_or(Incoming::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), Incoming::size_hint)
    }
}

impl Drop for DrainOnDrop {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take()
            && !self.ended
        {
            // A full or closed drain drops the body, and hyper closes as it always has.
            let _ = self.drain.try_send(inner);
        }
    }
}

/// Read `body` to its end within `deadline`, dropping each frame as it arrives, and stop
/// once more than the cap has been read. Nothing read is kept.
pub(super) async fn discard(mut body: Incoming, deadline: Duration) {
    let _ = tokio::time::timeout(deadline, async {
        let mut read = 0usize;
        while let Some(Ok(frame)) = body.frame().await {
            if let Some(data) = frame.data_ref() {
                read = read.saturating_add(data.len());
                if read > AUTH_JSON_BODY_LIMIT {
                    break;
                }
            }
        }
    })
    .await;
}
