//! Streaming HTTP proxy to the Python backend.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::CONNECTION;
use axum::http::{HeaderMap, HeaderName, Request, Response, Uri, Version};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Frame;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpStream;

use super::FrontDoorState;
use super::health::bad_gateway;
use super::worker_admission::{self, LegFence};
use crate::startup::StartForm;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The pooled HTTP client for one fence.
pub(crate) type FencedClient = Client<FencedConnector, Body>;

/// Dials the backend and refuses a connection made after the fence's generation ended, so
/// a pooled client never opens, or retries onto, a connection to a later worker.
#[derive(Clone)]
pub(crate) struct FencedConnector {
    http: HttpConnector,
    fence: Option<LegFence>,
}

impl tower_service::Service<Uri> for FencedConnector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connecting = self.http.call(uri);
        let fence = self.fence.clone();
        Box::pin(async move {
            let io = connecting.await?;
            if fence.is_some_and(|fence| !fence.holds()) {
                return Err(worker_admission::generation_ended().into());
            }
            Ok(io)
        })
    }
}

/// The pools behind a listener's client: one for an ungated door, and one for the current
/// worker generation, replaced when a later generation's request arrives.
struct Pools {
    ungated: FencedClient,
    generation: Mutex<Option<(u64, FencedClient)>>,
}

/// A listener's HTTP client to its backend target, built for the daemon's start form.
/// The pools sit behind an `Arc` so the door state stays small; clones share them.
#[derive(Clone)]
pub struct ProxyClient {
    pools: Arc<Pools>,
    form: StartForm,
    connect: Option<Duration>,
}

impl ProxyClient {
    /// Whether requests through this client may dial the backend target: only a
    /// daemon started with a worker has one to dial.
    pub fn forwards(&self) -> bool {
        self.form == StartForm::Worker
    }

    /// The same client on fresh pools whose every connect is bounded by `timeout`. A
    /// connect past it is a connect failure, so nothing was sent.
    pub fn with_connect_timeout(self, timeout: Duration) -> Self {
        let connect = Some(timeout);
        ProxyClient {
            pools: Arc::new(Pools {
                ungated: pool(None, connect),
                generation: Mutex::new(None),
            }),
            form: self.form,
            connect,
        }
    }

    /// The pool for a request admitted under `fence`, or `None` when a later generation's
    /// pool has replaced it, since that request's worker is gone.
    pub(crate) fn http(&self, fence: Option<LegFence>) -> Option<FencedClient> {
        let Some(fence) = fence else {
            return Some(self.pools.ungated.clone());
        };
        let mut slot = self
            .pools
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*slot {
            Some((generation, client)) if *generation == fence.generation() => {
                return Some(client.clone());
            }
            Some((generation, _)) if *generation > fence.generation() => return None,
            _ => {}
        }
        let generation = fence.generation();
        let client = pool(Some(fence), self.connect);
        *slot = Some((generation, client.clone()));
        Some(client)
    }
}

fn pool(fence: Option<LegFence>, connect: Option<Duration>) -> FencedClient {
    let mut http = HttpConnector::new();
    http.set_connect_timeout(connect);
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .pool_timer(TokioTimer::new())
        .build(FencedConnector { http, fence })
}

/// RFC 9110 section 7.6.1 connection-specific fields, removed in both directions.
const HOP_BY_HOP: [&str; 6] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "te",
    "transfer-encoding",
    "upgrade",
];

/// Idle pooled backend connections close before uvicorn's 5s keep-alive
/// expiry, so the proxy never reuses a connection the backend is closing.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// The worker form's client, which every door built without a start form keeps.
pub fn client() -> ProxyClient {
    client_for(StartForm::Worker)
}

/// The proxy client for a listener of a daemon started in `form`.
pub fn client_for(form: StartForm) -> ProxyClient {
    ProxyClient {
        pools: Arc::new(Pools {
            ungated: pool(None, None),
            generation: Mutex::new(None),
        }),
        form,
        connect: None,
    }
}

/// Forward `request` to the listener's backend. Bodies stream in both directions;
/// a refused connection yields the typed 503, any other failure a 502.
pub async fn forward(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    match try_forward(state, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(state),
    }
}

/// A response extension marking a response the backend produced. Python's CORS layer
/// already decorated it, so the front door passes it through untouched.
#[derive(Clone, Copy, Debug)]
pub struct FromBackend;

/// Why the backend gave no answer.
#[derive(Debug)]
pub enum ForwardError {
    /// The backend refused the connection.
    Unavailable,
    /// The request could not be sent or the backend answered malformed.
    BadGateway(Box<dyn std::error::Error + Send + Sync>),
}

impl ForwardError {
    /// The typed 503 for a refused connection, else the 502.
    pub fn into_response(self, state: &FrontDoorState) -> Response<Body> {
        match self {
            Self::Unavailable => state.backend_unavailable(),
            Self::BadGateway(error) => bad_gateway(state.target, &*error),
        }
    }
}

/// Forwards `request` to the backend, returning the connect or upstream error
/// instead of building the 503 or 502.
pub async fn try_forward(
    state: &FrontDoorState,
    request: Request<Body>,
) -> Result<Response<Body>, ForwardError> {
    try_forward_with_fence(state, request, None).await
}

/// The old worker answers while its selected generation still owns the connection.
pub(super) async fn forward_stopping_hook(
    state: &FrontDoorState,
    request: Request<Body>,
    fence: LegFence,
) -> Response<Body> {
    if fence.holds_open_worker()
        && let Ok(response) = try_forward_with_fence(state, request, Some(fence.clone())).await
        && fence.holds_open_worker()
    {
        return response;
    }
    crate::admin_lifecycle::bodies::shutdown_in_progress()
}

async fn try_forward_with_fence(
    state: &FrontDoorState,
    request: Request<Body>,
    fence: Option<LegFence>,
) -> Result<Response<Body>, ForwardError> {
    if !state.client.forwards() {
        return Err(ForwardError::Unavailable);
    }
    let (mut parts, body) = request.into_parts();
    super::request_path::restore(&mut parts.uri, &mut parts.extensions);
    let fence = match fence {
        Some(fence) => Some(fence),
        None => worker_admission::admit(
            state.admission.as_ref(),
            &parts.method,
            parts.uri.path(),
            &parts.headers,
        )
        .map_err(|_| ForwardError::Unavailable)?,
    };
    let Some(http) = state.client.http(fence) else {
        return Err(ForwardError::Unavailable);
    };
    let target = state.target;
    let removed = strip_hop_by_hop(&mut parts.headers);
    let body = strip_trailers(body, removed);
    let path_and_query = parts
        .uri
        .path_and_query()
        .map_or("/", |value| value.as_str());
    parts.uri = match Uri::builder()
        .scheme("http")
        .authority(target.to_string())
        .path_and_query(path_and_query)
        .build()
    {
        Ok(uri) => uri,
        Err(error) => return Err(ForwardError::BadGateway(error.into())),
    };
    parts.version = Version::HTTP_11;

    let request = Request::from_parts(parts, body);
    match http.request(request).await {
        Ok(response) => {
            let mut response = filter_response(response);
            response.extensions_mut().insert(FromBackend);
            Ok(response)
        }
        Err(error) if error.is_connect() => Err(ForwardError::Unavailable),
        Err(error) => Err(ForwardError::BadGateway(error.into())),
    }
}

/// Remove the fields named by `Connection` and the fixed hop-by-hop set.
pub fn strip_hop_by_hop(headers: &mut HeaderMap) -> Vec<HeaderName> {
    let mut removed: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|token| HeaderName::from_bytes(token.trim().as_bytes()).ok())
        .collect();
    removed.extend(HOP_BY_HOP.map(HeaderName::from_static));
    for name in &removed {
        headers.remove(name);
    }
    removed
}

/// Strip connection-specific fields from a backend response's headers and trailers.
pub fn filter_response<B>(response: Response<B>) -> Response<Body>
where
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    let (mut parts, body) = response.into_parts();
    let removed = strip_hop_by_hop(&mut parts.headers);
    Response::from_parts(parts, strip_trailers(body, removed))
}

/// RFC 9110 section 7.6.1 applies to trailer fields too: drop the `removed` names
/// from trailer frames as they stream past.
pub(super) fn strip_trailers<B>(body: B, removed: Vec<HeaderName>) -> Body
where
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    Body::new(body.map_frame(move |frame| match frame.into_trailers() {
        Ok(mut trailers) => {
            for name in &removed {
                trailers.remove(name);
            }
            Frame::trailers(trailers)
        }
        Err(frame) => frame,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn strips_fixed_and_connection_listed_fields() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONNECTION,
            HeaderValue::from_static("keep-alive, x-private"),
        );
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert("x-private", HeaderValue::from_static("1"));
        headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        headers.insert("x-kept", HeaderValue::from_static("yes"));

        strip_hop_by_hop(&mut headers);

        let names: Vec<&str> = headers.keys().map(HeaderName::as_str).collect();
        assert_eq!(names, vec!["x-kept"]);
    }
}
