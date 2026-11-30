//! WebSocket (and any other HTTP/1.1 upgrade) splice to the Python backend.

use axum::body::Body;
use axum::http::header::{CONNECTION, UPGRADE};
use axum::http::{HeaderMap, Request, Response, StatusCode, Uri};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};

use super::FrontDoorState;
use super::health::bad_gateway;
use super::proxy::filter_response;
use super::worker_admission;

/// True when the request asks to switch protocols (`Connection: upgrade` plus `Upgrade`).
pub fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(UPGRADE)
        && headers
            .get_all(CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

/// Forward the upgrade request on a dedicated backend connection. When the backend
/// answers 101, both legs are upgraded and bytes are copied verbatim until either
/// side closes, so extensions, ping/pong, close codes and backpressure pass through.
pub async fn splice(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    if !state.client.forwards() {
        return state.backend_unavailable();
    }
    let Ok(fence) = worker_admission::admit(
        state.admission.as_ref(),
        request.method(),
        request.uri().path(),
        request.headers(),
    ) else {
        return state.backend_unavailable();
    };
    let target = state.target;
    let stream = match worker_admission::connect_leg(target, fence.as_ref()).await {
        Ok(stream) => stream,
        Err(_) => return state.backend_unavailable(),
    };
    splice_over(stream, request, &target.to_string()).await
}

/// Run the same upgrade exchange over an already connected TCP or pinned TLS stream.
pub async fn splice_over<S>(stream: S, mut request: Request<Body>, target: &str) -> Response<Body>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let client_upgrade = hyper::upgrade::on(&mut request);
    let (mut sender, connection) = match http1::handshake(TokioIo::new(stream)).await {
        Ok(pair) => pair,
        Err(error) => return bad_gateway(target, error),
    };
    tokio::spawn(connection.with_upgrades());

    let (mut parts, body) = request.into_parts();
    super::request_path::restore(&mut parts.uri, &mut parts.extensions);
    if let Some(path_and_query) = parts.uri.path_and_query() {
        parts.uri = Uri::from(path_and_query.clone());
    }
    let mut response = match sender.send_request(Request::from_parts(parts, body)).await {
        Ok(response) => response,
        Err(error) => return bad_gateway(target, error),
    };
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        // A refused upgrade is an ordinary response; the 101 handshake keeps its headers.
        return filter_response(response);
    }

    let backend_upgrade = hyper::upgrade::on(&mut response);
    tokio::spawn(async move {
        let (Ok(client), Ok(backend)) = tokio::join!(client_upgrade, backend_upgrade) else {
            return;
        };
        let mut client = TokioIo::new(client);
        let mut backend = TokioIo::new(backend);
        // Either leg ending, cleanly or by reset, ends the splice; there is no one to report to.
        let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
    });
    response.map(Body::new)
}
