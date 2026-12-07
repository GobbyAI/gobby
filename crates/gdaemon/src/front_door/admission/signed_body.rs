//! The bounded read of a request body that may still be forwarded afterwards. Admission reads
//! a signed protected-runs body with it, which the MAC binds, before the route family decides
//! whether it claims the request, so a refused read must leave the body as it arrived: a
//! request that is forwarded afterwards carries every byte the client sent, and its trailers,
//! or fails as the client's body failed.

use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::task::Poll;

use axum::body::Body;
use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::stream::{self, Stream, StreamExt};
use http_body_util::{BodyStream, StreamBody};
use hyper::body::{Body as _, Frame};
use tokio::time::{Instant, sleep_until};

use crate::front_door::pre_proof::PRE_PROOF_DEADLINE;

/// Reads `body` when it holds at most `limit` data bytes, returning them and leaving a body
/// that yields the same bytes and trailers. The data read is held in one buffer that never
/// exceeds `limit`, in data or in allocation, however many frames carried it. Trailers are held
/// outside `limit`: the front door serves HTTP/1 only, where hyper caps chunked trailers at
/// 16 KiB before they reach this read. A body over the bound, or one whose read
/// fails, returns `None` and leaves a body that yields the bytes already read and then the
/// frame that crossed the bound with the unread remainder, or the original error.
///
/// The whole read runs under one deadline, [`PRE_PROOF_DEADLINE`] from entry, never reset by
/// a frame and checked before each one, since the body is read before the caller's credential
/// is proven. A read the
/// deadline cuts returns `None` and leaves the bytes already read and then the unread
/// remainder, so a request forwarded afterwards still carries every byte.
pub(crate) async fn read_bounded(body: &mut Body, limit: usize) -> Option<Bytes> {
    let deadline = Instant::now() + PRE_PROOF_DEADLINE;
    let mut expiry = pin!(sleep_until(deadline));
    let mut original = std::mem::take(body);
    let mut buffer: Vec<u8> = Vec::new();
    let mut trailers: Option<HeaderMap> = None;
    loop {
        // The deadline is polled before the body, so it wins over a frame ready at or after
        // it. Polling a frame takes nothing from the body until it yields, so a cut read drops
        // no byte.
        let next = poll_fn(|cx| {
            if expiry.as_mut().poll(cx).is_ready() || Instant::now() >= deadline {
                return Poll::Ready(None);
            }
            Pin::new(&mut original).poll_frame(cx).map(Some)
        })
        .await;
        let Some(next) = next else {
            let read = held(Bytes::from(buffer), trailers);
            *body = rechain(read, BodyStream::new(original));
            return None;
        };
        let Some(frame) = next else {
            break;
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                let read = held(Bytes::from(buffer), trailers);
                *body = rechain(read, stream::once(async { Err(error) }));
                return None;
            }
        };
        match frame.into_data() {
            // `buffer.len() <= limit` holds on every pass, so the subtraction cannot wrap.
            Ok(data) if data.len() > limit - buffer.len() => {
                let mut read = held(Bytes::from(buffer), trailers);
                read.push(Frame::data(data));
                *body = rechain(read, BodyStream::new(original));
                return None;
            }
            Ok(data) => {
                let needed = buffer.len() + data.len();
                if needed > buffer.capacity() {
                    // Grow by doubling but never past the bound, so the allocation stays
                    // within `limit` too, not only the data in it.
                    let target = needed.max(buffer.capacity() * 2).min(limit);
                    buffer.reserve_exact(target - buffer.len());
                }
                buffer.extend_from_slice(&data);
            }
            Err(frame) => {
                if let Ok(more) = frame.into_trailers() {
                    let kept = trailers.get_or_insert_with(HeaderMap::new);
                    for (name, value) in &more {
                        kept.append(name, value.clone());
                    }
                }
            }
        }
    }
    let bytes = Bytes::from(buffer);
    // A body with no trailers is put back whole, so it keeps its exact length.
    *body = if trailers.is_some() {
        rechain(held(bytes.clone(), trailers), stream::empty())
    } else {
        Body::from(bytes.clone())
    };
    Some(bytes)
}

/// The frames holding what was read so far: the data, when there is any, then the trailers,
/// when they arrived.
fn held(data: Bytes, trailers: Option<HeaderMap>) -> Vec<Frame<Bytes>> {
    let data = (!data.is_empty()).then(|| Frame::data(data));
    data.into_iter()
        .chain(trailers.map(Frame::trailers))
        .collect()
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
