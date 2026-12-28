//! The HTTP proxy of the dev UI: one request answered by the Vite dev server on loopback.
//!
//! It does what `vite_proxy` does (`src/gobby/servers/_app_ui.py:242-272`) with httpx 0.28.1
//! and httpcore: the whole request is sent, and only then is the answer read, to its end.
//! hyper's client reads while it writes and gives up an upload that is answered early, so the
//! request is written here, and hyper reads the answer alone.
//!
//! Each request has its own connection, where httpx may use one again. Bodies have no limit and
//! are relayed as they are, a compressed one too.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use axum::body::{Body, HttpBody as _};
use axum::http::header::{CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use bytes::{Buf, Bytes};
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::{Instant, Sleep, sleep, timeout};

use super::hmr::quote;
use crate::auth_family::status::global_handler_answer;
use crate::front_door::health::json_response;
use crate::front_door::request_path;
use crate::websocket::transport_support::status_only;

/// `httpx.AsyncClient(timeout=30.0)` (`src/gobby/servers/_app_ui.py:239`): for the wait for a
/// free connection, the connect, each write and each read.
const TIMEOUT: Duration = Duration::from_secs(30);

/// `max_connections` of httpx's `DEFAULT_LIMITS` (`httpx/_config.py:247`), which Python's one
/// client for all requests keeps. A request beyond them waits for a free one.
pub(super) static CONNECTIONS: Semaphore = Semaphore::const_new(100);

/// `MAX_INCOMPLETE_EVENT_SIZE` (`httpcore/_async/http11.py:45`), the longest head of an answer.
const HEAD_LIMIT: usize = 100 * 1024;

/// `_HOP_BY_HOP_HEADERS` (`src/gobby/servers/_app_ui.py:34-45`).
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// `PATH_SAFE` (`httpx/_urlparse.py:55-61`), beside the unreserved characters.
const PATH_SAFE: &[u8] = b"!$%&'()*+,/:;=@[\\]^|";
/// `QUERY_SAFE` (`httpx/_urlparse.py:49-51`), beside the unreserved characters.
const QUERY_SAFE: &[u8] = b"!$%&'()*+,/:;=@[\\]^|?`{}";

type Answer = Response<Bytes>;

/// Answers one dev UI request from the Vite dev server on `ui_port`.
pub async fn proxy(request: Request<Body>, ui_port: u16) -> Response<Body> {
    let method = request.method().clone();
    let path = request_path::of(&request).into_owned();
    match exchange(request, &path, ui_port).await {
        Ok(Some(answer)) => relayed(answer)
            .unwrap_or_else(|error| global_handler_answer(method.as_str(), "dev UI proxy", &error)),
        Ok(None) => {
            tracing::debug!("dev UI proxy: the client left before its body was complete");
            status_only(StatusCode::from_u16(499).expect("499 is a status code"))
        }
        Err(error) => {
            tracing::debug!(
                error = format!("{error:#}"),
                "dev UI proxy: no answer from Vite"
            );
            let body = json!({"detail": "Vite dev server unavailable"});
            json_response(StatusCode::BAD_GATEWAY, body, false)
        }
    }
}

/// Vite's answer, or `None` when the client left during its upload.
async fn exchange(
    request: Request<Body>,
    path: &str,
    ui_port: u16,
) -> anyhow::Result<Option<Answer>> {
    let target = target(path, request.uri().query().unwrap_or_default())?;
    let (parts, body) = request.into_parts();
    // httpx sends chunks where the client named no length, for a request without a body too.
    // Here that one has no framing.
    let chunked = parts.headers.contains_key(TRANSFER_ENCODING)
        || !(parts.headers.contains_key(CONTENT_LENGTH) || body.is_end_stream());
    let head = head(&parts.method, &target, &parts.headers, chunked, ui_port);

    let _connection = timeout(TIMEOUT, CONNECTIONS.acquire())
        .await
        .context("no connection became free")??;
    let mut vite = timeout(TIMEOUT, TcpStream::connect(("localhost", ui_port)))
        .await
        .context("Vite did not take the connection")??;
    vite.set_nodelay(true)?;
    if !upload(&mut vite, &head, body, chunked).await? {
        return Ok(None);
    }
    answer(vite, parts.method).await.map(Some)
}

/// The target httpx reads from the decoded path and the raw query
/// (`src/gobby/servers/_app_ui.py:246-248`). It splits the two where the first `?` and `#`
/// now are, and escapes each part (`httpx/_urlparse.py:213-345`).
fn target(path: &str, query: &str) -> anyhow::Result<String> {
    let mut address = path.to_owned();
    if !query.is_empty() {
        address.push('?');
        address.push_str(query);
    }
    ensure!(
        !address.bytes().any(|byte| byte.is_ascii_control()),
        "the address has a control character"
    );
    let (address, _fragment) = address.split_once('#').unwrap_or((&address, ""));
    let (path, query) = match address.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (address, None),
    };
    let mut target = quote(&without_dot_segments(path), PATH_SAFE);
    if target.is_empty() {
        target.push('/');
    }
    if let Some(query) = query {
        target.push('?');
        target.push_str(&quote(query, QUERY_SAFE));
    }
    Ok(target)
}

/// `normalize_path` (`httpx/_urlparse.py:447-475`).
fn without_dot_segments(path: &str) -> String {
    let mut kept = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            ".." => {
                if kept != [""] {
                    kept.pop();
                }
            }
            _ => kept.push(segment),
        }
    }
    kept.join("/")
}

/// The request line and the headers Vite gets: the client's without its `Host` and the
/// hop-by-hop ones, and the last value of a repeated one
/// (`src/gobby/servers/_app_ui.py:222-227`).
fn head(
    method: &Method,
    target: &str,
    headers: &HeaderMap,
    chunked: bool,
    ui_port: u16,
) -> Vec<u8> {
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nhost: localhost:{ui_port}\r\nconnection: close\r\n")
            .into_bytes();
    for name in headers.keys() {
        // With chunks, a length says nothing, and Vite must not go by it.
        if hop_by_hop(name) || name == HOST || (chunked && name == CONTENT_LENGTH) {
            continue;
        }
        if let Some(value) = headers.get_all(name).iter().next_back() {
            head.extend_from_slice(name.as_str().as_bytes());
            head.extend_from_slice(b": ");
            head.extend_from_slice(value.as_bytes());
            head.extend_from_slice(b"\r\n");
        }
    }
    if chunked {
        head.extend_from_slice(b"transfer-encoding: chunked\r\n");
    }
    head.extend_from_slice(b"\r\n");
    head
}

fn hop_by_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP.contains(&name.as_str())
}

/// Sends the whole request, and says whether the client stayed for it. No timer runs while the
/// client holds back its next part.
async fn upload(
    vite: &mut TcpStream,
    head: &[u8],
    mut body: Body,
    chunked: bool,
) -> anyhow::Result<bool> {
    send(vite, head).await?;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return Ok(false);
        };
        // Trailers go no further, and an empty chunk would end the body.
        let Some(data) = frame.into_data().ok().filter(|data| !data.is_empty()) else {
            continue;
        };
        if chunked {
            let size = Bytes::from(format!("{:x}\r\n", data.len()));
            send(vite, size.chain(data).chain(&b"\r\n"[..])).await?;
        } else {
            send(vite, data).await?;
        }
    }
    if chunked {
        send(vite, &b"0\r\n\r\n"[..]).await?;
    }
    Ok(true)
}

/// One write to Vite. httpcore goes on to read an answer when Vite has hung up
/// (`httpcore/_async/http11.py:89-95`), but the broken connection then gives it none, so a
/// failed write is the end here.
async fn send(vite: &mut TcpStream, mut bytes: impl Buf) -> anyhow::Result<()> {
    timeout(TIMEOUT, vite.write_all_buf(&mut bytes))
        .await
        .context("Vite took no more of the request")??;
    Ok(())
}

/// Reads the answer to a `method` request to its end.
async fn answer(vite: TcpStream, method: Method) -> anyhow::Result<Answer> {
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(HEAD_LIMIT)
        // The shortest header line has four bytes, so the limit above is the one that counts.
        .max_headers(HEAD_LIMIT / 4)
        .handshake(TokioIo::new(AnswerStream::new(vite)))
        .await?;
    let mut sent = Request::new(Body::empty());
    *sent.method_mut() = method;
    let answer = async move {
        let (parts, body) = sender.send_request(sent).await?.into_parts();
        // hyper passes over the other informational answers, as httpcore does.
        ensure!(
            parts.status != StatusCode::SWITCHING_PROTOCOLS,
            "Vite switched protocols unasked"
        );
        let body = body.collect().await?.to_bytes();
        anyhow::Ok(Response::from_parts(parts, body))
    };
    // An error of the connection that matters to the answer is the answer's error too.
    let (_, answer) = tokio::join!(connection, answer);
    answer
}

/// The connection to Vite once the request is sent, for hyper to read the answer from. What
/// hyper writes is a request in place of the one that was sent, and goes nowhere.
struct AnswerStream {
    vite: TcpStream,
    /// hyper refuses bytes that are there before it has asked.
    asked: bool,
    overdue: Pin<Box<Sleep>>,
}

impl AnswerStream {
    fn new(vite: TcpStream) -> Self {
        Self {
            vite,
            asked: false,
            overdue: Box::pin(sleep(TIMEOUT)),
        }
    }
}

impl AsyncRead for AnswerStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.asked {
            return Poll::Pending;
        }
        let read = Pin::new(&mut self.vite).poll_read(context, buffer);
        if read.is_ready() {
            self.overdue.as_mut().reset(Instant::now() + TIMEOUT);
            return read;
        }
        ready!(self.overdue.as_mut().poll(context));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncWrite for AnswerStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.asked = true;
        // A read that waited for this runs in the same task.
        context.waker().wake_by_ref();
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The answer as Starlette sends it on (`src/gobby/servers/_app_ui.py:268-272`). An error is a
/// header that Starlette cannot write, which nothing handles there.
fn relayed(answer: Answer) -> anyhow::Result<Response<Body>> {
    let (parts, body) = answer.into_parts();
    let utf8 = parts
        .headers
        .values()
        .all(|value| std::str::from_utf8(value.as_bytes()).is_ok());
    let mut headers = HeaderMap::new();
    for name in parts.headers.keys().filter(|name| !hop_by_hop(name)) {
        let values = parts.headers.get_all(name).iter();
        let mut values: Vec<_> = values.map(HeaderValue::as_bytes).collect();
        if name == CONTENT_LENGTH {
            // hyper has refused lengths that differ, and h11 makes equal ones one.
            values.truncate(1);
        }
        let mut value = values.join(&b", "[..]);
        if utf8 {
            // Read as UTF-8 (`httpx/_models.py:166-189`) and written as Latin-1
            // (`starlette/responses.py:64`).
            value = std::str::from_utf8(&value)?
                .chars()
                .map(u8::try_from)
                .collect::<Result<_, _>>()
                .with_context(|| format!("Vite's {name} is not Latin-1"))?;
        }
        headers.insert(name, HeaderValue::from_bytes(&value)?);
    }
    // `starlette/responses.py:69-76`.
    let no_length = [StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED];
    if !no_length.contains(&parts.status) {
        headers
            .entry(CONTENT_LENGTH)
            .or_insert_with(|| body.len().into());
    }
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = parts.status;
    *response.headers_mut() = headers;
    Ok(response)
}
