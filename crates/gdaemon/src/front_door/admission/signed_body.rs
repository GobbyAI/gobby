//! The bounded read of a signed protected-runs body, which the MAC binds. The read runs before
//! the route family decides whether it claims the request, so a refused read must leave the
//! body as it arrived: a request that is forwarded afterwards carries every frame the client
//! sent, or fails as the client's body failed.

use axum::body::Body;
use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream, StreamExt};
use http_body_util::{BodyExt, BodyStream, StreamBody};
use hyper::body::Frame;

/// Reads `body` when it holds at most `limit` data bytes, returning them and leaving a body
/// that yields the same frames. A body over the bound, or one whose read fails, returns `None`
/// and leaves a body that yields the frames already read and then the unread remainder, or the
/// original error.
pub(super) async fn read_bounded(body: &mut Body, limit: usize) -> Option<Bytes> {
    let mut original = std::mem::take(body);
    let mut frames = Vec::new();
    let mut read = 0_usize;
    while let Some(frame) = original.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                *body = rechain(frames, stream::once(async { Err(error) }));
                return None;
            }
        };
        read = read.saturating_add(frame.data_ref().map_or(0, Bytes::len));
        frames.push(frame);
        if read > limit {
            *body = rechain(frames, BodyStream::new(original));
            return None;
        }
    }
    let mut bytes = BytesMut::with_capacity(read);
    for data in frames.iter().filter_map(Frame::data_ref) {
        bytes.extend_from_slice(data);
    }
    let bytes = bytes.freeze();
    // A body with no trailers is put back whole, so it keeps its exact length.
    *body = if frames.iter().any(Frame::is_trailers) {
        rechain(frames, stream::empty())
    } else {
        Body::from(bytes.clone())
    };
    Some(bytes)
}

/// A body yielding `frames` and then `rest`.
fn rechain<S>(frames: Vec<Frame<Bytes>>, rest: S) -> Body
where
    S: Stream<Item = Result<Frame<Bytes>, axum::Error>> + Send + 'static,
{
    Body::new(StreamBody::new(
        stream::iter(frames.into_iter().map(Ok)).chain(rest),
    ))
}
