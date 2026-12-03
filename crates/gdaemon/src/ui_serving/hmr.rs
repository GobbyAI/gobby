//! The Vite HMR WebSocket proxy: one browser socket relayed to the dev server on loopback.
//!
//! It does what `_proxy_websocket` and `_mount_vite_hmr_proxy` do
//! (`src/gobby/servers/_app_ui.py:91-200`), with the limits Python leaves at the defaults of
//! its two libraries: websockets 16.0 towards Vite, uvicorn 0.40.0 towards the browser.
//!
//! The handshake with Vite runs on hyper's client. tungstenite's refuses a server that
//! chooses none of the subprotocols it was offered, which Python's client accepts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use axum::body::Body;
use axum::http::header::{
    CONNECTION, CONTENT_TYPE, HOST, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_EXTENSIONS,
    SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use axum::http::{HeaderValue, Request, Response, StatusCode};
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use gobby_core::admission::query_pairs;
use hyper::client::conn::http1;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::front_door::request_path;
use crate::front_door::ws::is_upgrade;
use crate::websocket::transport_support::{close_frame, handshake, status_only};

/// `open_timeout` of `websockets.connect` (`websockets/asyncio/client.py:315`).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// `ping_interval` and `ping_timeout` of `websockets.connect`, which are equal
/// (`websockets/asyncio/client.py:316-317`): a pong is overdue when the next ping is due.
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// `close_timeout` of `websockets.connect` (`websockets/asyncio/client.py:318`).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// `max_size` of `websockets.connect` (`websockets/asyncio/client.py:320`).
const VITE_MESSAGE_LIMIT: usize = 1 << 20;
/// `ws_max_size` of `uvicorn.Config` (`uvicorn/config.py:189`).
const CLIENT_MESSAGE_LIMIT: usize = 16 << 20;

/// What websockets leaves unescaped in an address that is not ASCII (`websockets/uri.py:13`).
const DELIMS: &[u8] = b":/?#[]@!$&'()*+,;=";

type Socket = WebSocketStream<TokioIo<Upgraded>>;

/// How a relay ended: the close frame owed to the client, and the one owed to Vite.
type Ending = (CloseFrame, CloseFrame);

/// Answers one `/__vite_hmr` upgrade request from the Vite dev server on `ui_port`.
///
/// Vite is dialled before the client is accepted, so a dev server that is down, silent or
/// unwilling refuses the client's handshake. Of the request, only the target and the
/// subprotocols reach Vite.
pub async fn proxy(mut request: Request<Body>, ui_port: u16) -> Response<Body> {
    let mut response = match handshake(&request) {
        Ok(response) => response,
        Err(refusal) => return *refusal,
    };
    let protocols = requested_subprotocols(&request);
    let upstream = upstream_request(&request, &protocols, ui_port);
    let upgrade = hyper::upgrade::on(&mut request);
    let dialled = async { dial(upstream?, &protocols, ui_port).await };
    let (vite, protocol) = match timeout(OPEN_TIMEOUT, dialled).await {
        Ok(Ok(opened)) => opened,
        Ok(Err(error)) => {
            tracing::debug!(error = format!("{error:#}"), "HMR proxy: no socket to Vite");
            return forbidden();
        }
        Err(_) => {
            tracing::debug!("HMR proxy: Vite did not answer the handshake in time");
            return forbidden();
        }
    };
    if let Some(protocol) = protocol {
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, protocol);
    }
    tokio::spawn(async move {
        if let Ok(client) = upgrade.await {
            relay(
                socket(client, Role::Server, CLIENT_MESSAGE_LIMIT).await,
                socket(vite, Role::Client, VITE_MESSAGE_LIMIT).await,
            )
            .await;
        }
    });
    response
}

/// uvicorn's answer to a socket the application closes before it accepts it
/// (`uvicorn/protocols/websockets/websockets_sansio_impl.py:322-336`).
fn forbidden() -> Response<Body> {
    let mut response = status_only(StatusCode::FORBIDDEN);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// `_requested_websocket_subprotocols` (`src/gobby/servers/_app_ui.py:203-210`).
fn requested_subprotocols(request: &Request<Body>) -> Vec<String> {
    request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .map(|protocol| String::from_utf8_lossy(protocol).trim().to_owned())
        .filter(|protocol| !protocol.is_empty())
        .collect()
}

/// The handshake Vite gets. It copies nothing from the client's headers but `protocols`.
fn upstream_request(
    request: &Request<Body>,
    protocols: &[String],
    ui_port: u16,
) -> anyhow::Result<Request<Body>> {
    let mut upstream = Request::get(upstream_target(request)?)
        .header(HOST, format!("localhost:{ui_port}"))
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_KEY, generate_key())
        .header(SEC_WEBSOCKET_VERSION, "13");
    if !protocols.is_empty() {
        upstream = upstream.header(SEC_WEBSOCKET_PROTOCOL, protocols.join(", "));
    }
    upstream
        .body(Body::empty())
        .context("the handshake is not one HTTP can carry")
}

/// The target Vite is asked for: the decoded path and the query Starlette encodes again
/// (`src/gobby/servers/_app_ui.py:190-198`), as `parse_uri` then reads the two together
/// (`websockets/uri.py:60-108`).
fn upstream_target(request: &Request<Body>) -> anyhow::Result<String> {
    let path = request_path::of(request);
    let mut address = match &*path {
        "/__vite_hmr/" => "/__vite_hmr".to_owned(),
        path => path.to_owned(),
    };
    let query: Vec<_> = query_pairs(request.uri().query().unwrap_or_default())
        .iter()
        .map(|(name, value)| format!("{}={}", quote_plus(name), quote_plus(value)))
        .collect();
    if !query.is_empty() {
        address.push('?');
        address.push_str(&query.join("&"));
    }
    // `urlsplit` drops these three wherever they stand.
    address.retain(|character| !matches!(character, '\t' | '\r' | '\n'));

    let (address, fragment) = address.split_once('#').unwrap_or((&address, ""));
    ensure!(fragment.is_empty(), "the address has a fragment");
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    let (path, query) = if address.is_ascii() {
        (path.to_owned(), query.to_owned())
    } else {
        (quote(path, DELIMS), quote(query, DELIMS))
    };
    Ok(if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    })
}

/// `urllib.parse.quote`: escapes every byte that is neither unreserved nor in `safe`.
fn quote(text: &str, safe: &[u8]) -> String {
    let mut quoted = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) || safe.contains(&byte) {
            quoted.push(char::from(byte));
        } else {
            quoted.push_str(&format!("%{byte:02X}"));
        }
    }
    quoted
}

/// `urllib.parse.quote_plus`.
fn quote_plus(text: &str) -> String {
    quote(text, b" ").replace(' ', "+")
}

/// Opens the socket to Vite and gives the subprotocol it chose. A redirect is a refusal, and
/// no extension is offered.
async fn dial(
    request: Request<Body>,
    protocols: &[String],
    ui_port: u16,
) -> anyhow::Result<(Upgraded, Option<HeaderValue>)> {
    let key = request.headers()[SEC_WEBSOCKET_KEY].clone();
    let stream = TcpStream::connect(("localhost", ui_port)).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    let exchange = async move {
        let response = sender.send_request(request).await?;
        let protocol = accepted(&response, &key, protocols)?;
        let upgraded = hyper::upgrade::on(response).await?;
        anyhow::Ok((upgraded, protocol))
    };
    // Driven here and not in a task, so a timeout or a refusal drops the connection too.
    let connection = async { anyhow::Ok(connection.with_upgrades().await?) };
    let ((), opened) = tokio::try_join!(connection, exchange)?;
    Ok(opened)
}

/// The checks of `ClientProtocol.process_response` (`websockets/client.py:131-174`), and the
/// subprotocol it yields: one that was offered, or none.
fn accepted<B>(
    response: &Response<B>,
    key: &HeaderValue,
    protocols: &[String],
) -> anyhow::Result<Option<HeaderValue>> {
    let headers = response.headers();
    let status = response.status();
    ensure!(
        status == StatusCode::SWITCHING_PROTOCOLS && is_upgrade(headers),
        "Vite answered {status}"
    );
    ensure!(
        headers
            .get(SEC_WEBSOCKET_ACCEPT)
            .is_some_and(|accept| *accept == derive_accept_key(key.as_bytes())),
        "Vite did not prove that it read the key"
    );
    ensure!(
        !headers.contains_key(SEC_WEBSOCKET_EXTENSIONS),
        "Vite chose an extension that was not offered"
    );
    let mut chosen = headers.get_all(SEC_WEBSOCKET_PROTOCOL).iter();
    let protocol = chosen.next();
    ensure!(
        chosen.next().is_none()
            && protocol.is_none_or(|protocol| protocols.iter().any(|offer| protocol == offer)),
        "Vite chose a subprotocol that was not offered"
    );
    Ok(protocol.cloned())
}

async fn socket(upgraded: Upgraded, role: Role, message_limit: usize) -> Socket {
    let config = WebSocketConfig::default()
        .max_message_size(Some(message_limit))
        .max_frame_size(Some(message_limit));
    WebSocketStream::from_raw_socket(TokioIo::new(upgraded), role, Some(config)).await
}

/// Relays messages both ways until one direction ends, which ends the other, then closes
/// both sockets (`src/gobby/servers/_app_ui.py:153-163`).
async fn relay(client: Socket, vite: Socket) {
    let (mut client_tx, mut client_rx) = client.split();
    let (mut vite_tx, mut vite_rx) = vite.split();
    let answered = AtomicBool::new(true);
    let (to_client, to_vite) = tokio::select! {
        ending = client_to_vite(&mut client_rx, &mut vite_tx, &answered) => ending,
        ending = vite_to_client(&mut vite_rx, &mut client_tx, &answered) => ending,
    };
    tokio::join!(
        // uvicorn hangs up once its close frame is written, without waiting for the answer.
        async move {
            close(&mut client_tx, to_client).await;
            drop((client_tx, client_rx));
        },
        async move {
            let hang_up = async {
                close(&mut vite_tx, to_vite).await;
                while let Some(Ok(_)) = vite_rx.next().await {}
            };
            let _ = timeout(CLOSE_TIMEOUT, hang_up).await;
        },
    );
}

/// Carries the client's messages to Vite, and pings Vite as `Connection.keepalive` does.
/// `answered` says whether Vite has answered the last ping.
async fn client_to_vite(
    client: &mut SplitStream<Socket>,
    vite: &mut SplitSink<Socket, Message>,
    answered: &AtomicBool,
) -> Ending {
    let ping_due = sleep(PING_INTERVAL);
    tokio::pin!(ping_due);
    loop {
        let message = tokio::select! {
            message = client.next() => match message {
                Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => message,
                Some(Ok(Message::Close(_))) | None => return (normal(), normal()),
                Some(Ok(_)) => continue,
                Some(Err(error)) => return (failure(&error), normal()),
            },
            () = &mut ping_due => {
                if !answered.swap(false, Ordering::Relaxed) {
                    let overdue = close_frame(CloseCode::Error, "keepalive ping timeout");
                    return (normal(), overdue);
                }
                ping_due.as_mut().reset(Instant::now() + PING_INTERVAL);
                Message::Ping(Bytes::new())
            }
        };
        if vite.send(message).await.is_err() {
            return (normal(), normal());
        }
    }
}

/// Carries Vite's messages to the client, empty ones included. Vite's close code stays here:
/// the client's is 1000 (`src/gobby/servers/_app_ui.py:147-151`).
async fn vite_to_client(
    vite: &mut SplitStream<Socket>,
    client: &mut SplitSink<Socket, Message>,
    answered: &AtomicBool,
) -> Ending {
    loop {
        match vite.next().await {
            Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                if client.send(message).await.is_err() {
                    return (normal(), normal());
                }
            }
            Some(Ok(Message::Pong(_))) => answered.store(true, Ordering::Relaxed),
            Some(Ok(Message::Close(_))) | None => return (normal(), normal()),
            Some(Ok(_)) => {}
            Some(Err(error)) => return (normal(), failure(&error)),
        }
    }
}

fn normal() -> CloseFrame {
    close_frame(CloseCode::Normal, "")
}

/// The close frame for a peer whose bytes could not be taken, with the codes websockets
/// uses on both sides (`websockets/protocol.py:611-627`).
fn failure(error: &WsError) -> CloseFrame {
    let code = match error {
        WsError::Capacity(_) => CloseCode::Size,
        WsError::Utf8(_) => CloseCode::Invalid,
        WsError::Protocol(_) => CloseCode::Protocol,
        _ => CloseCode::Normal,
    };
    close_frame(code, "")
}

/// Sends `frame`, or only the answer that is already queued when the peer closed first.
async fn close(sink: &mut SplitSink<Socket, Message>, frame: CloseFrame) {
    if sink.send(Message::Close(Some(frame))).await.is_err() {
        let _ = sink.flush().await;
    }
}
