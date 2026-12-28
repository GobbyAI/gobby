//! Shared helpers for the front-door integration tests.

#![allow(dead_code)] // Each test binary uses a different subset.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::bootstrap::{RouteBackend, TlsBootstrap, TlsMode};
use gobby_daemon::front_door::tls::{self, LoadedTls};
use gobby_daemon::serve::{PublicListener, serve};
use gobby_test_support::listeners::{bind_addr, bind_loopback, local_addr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::ServerName;

pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The example that serves in Rust mode with passing readiness probes.
pub fn rust_serve() -> PathBuf {
    serve_example("rust_runner_serve_fixture")
}

fn serve_example(name: &str) -> PathBuf {
    let example = Path::new(env!("CARGO_BIN_EXE_gdaemon"))
        .parent()
        .expect("the target directory")
        .join("examples")
        .join(name);
    assert!(
        example.is_file(),
        "build the examples first: {} is missing",
        example.display()
    );
    example
}

// Loopback socket hygiene. The side of a TCP connection that closes first holds its TIME_WAIT,
// and on macOS that keeps the port out of the ephemeral range for twice the MSL (30 s). Every
// listener a test binds to port 0 and every client connection takes a port from that range, so
// the tests that open connections in bulk close each one with a reset once its peer has closed:
// the peer has nothing left to send, so the reset loses no data, and it also ends the peer's
// half-closed socket, which leaves neither end in TIME_WAIT. macOS refuses `SO_LINGER` with
// EINVAL once a socket is shut down in both directions, so the linger is set before the local
// write side is shut down, and a failure to set it is returned, never dropped.

/// Closes a client connection whose answer was read to the peer's end of stream.
pub fn close_read_client(stream: &TcpStream) -> std::io::Result<()> {
    match stream.set_zero_linger() {
        // The peer reset the connection after its end of stream, so the socket is already
        // disconnected (macOS then refuses the option with EINVAL) and holds no TIME_WAIT.
        Err(error)
            if error.kind() == std::io::ErrorKind::InvalidInput && stream.peer_addr().is_err() =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Serves one accepted connection with hyper's HTTP/1 server, then closes it. When the peer
/// closed first (a keep-alive client such as the front door's proxy pool hung up), the close is
/// a reset. When the server closes first (it answered `Connection: close`), the close is a
/// normal FIN, so the answer is delivered whole; a client that then resets
/// ([`close_read_client`]) leaves no TIME_WAIT either.
pub async fn serve_http1<S, B>(stream: TcpStream, service: S) -> std::io::Result<()>
where
    S: hyper::service::Service<
            hyper::Request<hyper::body::Incoming>,
            Response = hyper::Response<B>,
        >,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: hyper::body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    serve_http1_with_close_trace(stream, service, false).await
}

pub async fn serve_http1_with_close_trace<S, B>(
    mut stream: TcpStream,
    service: S,
    trace_close: bool,
) -> std::io::Result<()>
where
    S: hyper::service::Service<
            hyper::Request<hyper::body::Incoming>,
            Response = hyper::Response<B>,
        >,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: hyper::body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // The connection's own error is the peer's business; only the close is checked here.
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(
            hyper_util::rt::TokioIo::new(KeepWriteOpen(&mut stream)),
            service,
        )
        .await;
    let mut probe = [0_u8; 1];
    let read = stream.try_read(&mut probe);
    let endpoints = trace_close.then(|| (stream.local_addr(), stream.peer_addr()));
    let (branch, result) = match read {
        // The peer closed first, exactly the case `close_read_client` handles for a client.
        Ok(0) => ("eof-zero-linger", close_read_client(&stream)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            let result = match stream.shutdown().await {
                Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
                result => result,
            };
            ("would-block-shutdown", result)
        }
        // Unread bytes: the kernel resets the close itself.
        Ok(_) => ("unread-bytes", Ok(())),
        // The peer reset the connection, so nothing of it is left to close.
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => ("peer-reset", Ok(())),
        Err(error) => ("read-error", Err(error)),
    };
    if let Some((local, peer)) = endpoints {
        eprintln!(
            "recorded target close: local={local:?} peer={peer:?} branch={branch} result={result:?}"
        );
    }
    result
}

/// A stream whose write-side shutdown is left to [`serve_http1`], which needs the write side
/// open to set the linger it closes with.
struct KeepWriteOpen<'a>(&'a mut TcpStream);

impl AsyncRead for KeepWriteOpen<'_> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for KeepWriteOpen<'_> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // Flush what is written; the shutdown itself happens in `serve_http1`.
        std::pin::Pin::new(&mut *self.0).poll_flush(cx)
    }
}

/// Start a front door on an ephemeral port that proxies to `backend`.
pub async fn start_front_door(backend: SocketAddr) -> SocketAddr {
    let listener = bind_loopback(0).await.expect("bind front door");
    let addr = local_addr(&listener).expect("front door addr");
    tokio::spawn(async move {
        let routes = BTreeMap::new();
        serve(
            vec![PublicListener {
                listener,
                backend,
                ws_listener: false,
            }],
            &routes,
            None,
            Arc::new(
                gobby_daemon::front_door::auth::AuthState::new(
                    "test-secret".into(),
                    None,
                    Default::default(),
                )
                .expect("auth"),
            ),
            std::future::pending(),
        )
        .await
        .expect("front door serve");
    });
    addr
}

/// Start a front door on `127.0.0.1:0` with TLS from `config` and the given routes.
pub async fn start_tls_front_door(
    backend: SocketAddr,
    config: Arc<ServerConfig>,
    routes: BTreeMap<String, RouteBackend>,
) -> SocketAddr {
    start_front_door_on(
        "127.0.0.1:0".parse().expect("addr"),
        backend,
        Some(config),
        routes,
    )
    .await
}

/// Start a front door bound at `bind`, with optional TLS and the given routes.
pub async fn start_front_door_on(
    bind: SocketAddr,
    backend: SocketAddr,
    config: Option<Arc<ServerConfig>>,
    routes: BTreeMap<String, RouteBackend>,
) -> SocketAddr {
    let listener = bind_addr(bind).await.expect("bind front door");
    let addr = local_addr(&listener).expect("front door addr");
    tokio::spawn(async move {
        serve(
            vec![PublicListener {
                listener,
                backend,
                ws_listener: false,
            }],
            &routes,
            config,
            Arc::new(
                gobby_daemon::front_door::auth::AuthState::new(
                    "test-secret".into(),
                    None,
                    Default::default(),
                )
                .expect("auth"),
            ),
            std::future::pending(),
        )
        .await
        .expect("front door serve");
    });
    addr
}

/// A self-signed front-door pair generated by `tls::load` in its own directory.
pub struct TestCert {
    pub dir: tempfile::TempDir,
    pub loaded: LoadedTls,
    pub cert_pem: Vec<u8>,
}

/// `self-signed` TLS settings whose files live in `dir`.
pub fn self_signed_settings(dir: &Path, sans: &[&str]) -> TlsBootstrap {
    TlsBootstrap {
        mode: TlsMode::SelfSigned,
        cert: dir.join("front_door.crt").display().to_string(),
        key: dir.join("front_door.key").display().to_string(),
        sans: sans.iter().map(|name| (*name).to_owned()).collect(),
    }
}

/// Generate a fresh self-signed pair for `bind_host`.
pub fn self_signed(bind_host: &str, sans: &[&str]) -> TestCert {
    let dir = tempfile::tempdir().expect("tempdir");
    let loaded = tls::load(&self_signed_settings(dir.path(), sans), bind_host)
        .expect("generate self-signed pair")
        .expect("self-signed mode loads a pair");
    let cert_pem = std::fs::read(dir.path().join("front_door.crt")).expect("read cert");
    TestCert {
        dir,
        loaded,
        cert_pem,
    }
}

/// Open a TLS connection to `addr` trusting only `pinned_pem`.
pub async fn tls_connect(
    addr: SocketAddr,
    pinned_pem: &[u8],
) -> std::io::Result<TlsStream<TcpStream>> {
    let config = tls::pinned_client_config(pinned_pem).expect("pinned client config");
    let connector = TlsConnector::from(Arc::new(config));
    let stream = TcpStream::connect(addr).await?;
    connector
        .connect(ServerName::from(addr.ip()).to_owned(), stream)
        .await
}

/// This machine's outbound non-loopback IPv4 address, when it has one. A UDP
/// `connect` only picks a route; no packet is sent.
pub fn local_non_loopback_ipv4() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// An address nothing listens on. Port 1 is privileged, so no unprivileged test can bind it, and
/// a connect is refused at once. A released ephemeral port can be bound by a parallel test's
/// listener, which then answers the proxied request instead of refusing it.
pub async fn refused_addr() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
}

/// The most request-head bytes [`recording_listener`] reads from one connection.
const RECORDED_HEAD_LIMIT: usize = 64 * 1024;

/// A backend stand-in bound at `addr` that counts every connection it accepts. For each one it
/// reads the request head (at most [`RECORDED_HEAD_LIMIT`] bytes, for at most [`TIMEOUT`]), answers
/// `200 recorded` with `connection: close` and closes, so every forwarded request opens its own
/// connection and a forwarded answer is recognizable. Returns the bound address and the count.
pub async fn recording_listener(addr: SocketAddr) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = bind_addr(addr).await.expect("bind the recording listener");
    let bound = local_addr(&listener).expect("the recording listener's address");
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let read_head = async {
                    while !head.windows(4).any(|window| window == b"\r\n\r\n")
                        && head.len() < RECORDED_HEAD_LIMIT
                    {
                        let mut chunk = [0_u8; 4096];
                        match stream.read(&mut chunk).await {
                            Ok(read) if read > 0 => head.extend_from_slice(&chunk[..read]),
                            _ => break,
                        }
                    }
                };
                let _ = tokio::time::timeout(TIMEOUT, read_head).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 8\r\n\
                          connection: close\r\n\r\nrecorded",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (bound, accepted)
}

/// Watches a [`recording_listener`]'s `count` for `window` and panics as soon as it is not zero:
/// a connection that arrives late, after the answers were read, still fails the check.
pub async fn assert_never_dialed(count: &AtomicUsize, window: Duration) {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "nothing dialed the backend target"
        );
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What a raw WS backend saw: its upgrade request head, then every client byte after the head
/// through the end of the client leg.
pub struct WsCapture {
    pub request_head: String,
    pub received: Vec<u8>,
}

/// A raw WebSocket backend for one connection. It answers the upgrade with 101 and
/// `permessage-deflate`, reads `expect_len` bytes, writes `reply` and its end of stream, then reads
/// on until the client leg ends and reports every byte it read. The client ends its leg by closing
/// its side, so a caller closes its client before it awaits the capture. A leg still open after
/// [`TIMEOUT`] is reported as nothing: the capture's sender is dropped, never sent a partial leg.
pub async fn ws_backend(
    expect_len: usize,
    reply: Vec<u8>,
) -> (SocketAddr, oneshot::Receiver<WsCapture>) {
    let listener = bind_loopback(0).await.expect("bind ws backend");
    let addr = local_addr(&listener).expect("ws backend addr");
    let (done, captured) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let (request_head, mut received) = read_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\
                  sec-websocket-accept: stub\r\nsec-websocket-extensions: permessage-deflate\r\n\r\n",
            )
            .await
            .expect("write 101");
        while received.len() < expect_len {
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).await.expect("read frames");
            assert_ne!(read, 0, "client leg closed early");
            received.extend_from_slice(&chunk[..read]);
        }
        stream.write_all(&reply).await.expect("write reply");
        // The stub's end of stream goes out with its reply. Client bytes that still arrive after
        // it are part of the client leg, however late they come. The client's end of stream or a
        // read error ends the leg; a leg still open at the deadline sends no capture.
        let _ = stream.shutdown().await;
        let read_leg = async {
            let mut chunk = [0_u8; 4096];
            while let Ok(read) = stream.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                received.extend_from_slice(&chunk[..read]);
            }
        };
        if tokio::time::timeout(TIMEOUT, read_leg).await.is_err() {
            return;
        }
        let _ = done.send(WsCapture {
            request_head,
            received,
        });
    });
    (addr, captured)
}

/// Open a raw WS upgrade through `front_door`; returns the stream, the response head,
/// and any frame bytes that arrived with it.
pub async fn ws_client(front_door: SocketAddr, path: &str) -> (TcpStream, String, Vec<u8>) {
    let mut stream = TcpStream::connect(front_door)
        .await
        .expect("connect front door");
    let (head, rest) = ws_upgrade(&mut stream, front_door, path, "").await;
    (stream, head, rest)
}

/// Send a WS upgrade for `path` on an open stream, with `extra` header lines
/// (each ending in CRLF); returns the response head and any bytes after it.
pub async fn ws_upgrade<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host: SocketAddr,
    path: &str,
    extra: &str,
) -> (String, Vec<u8>) {
    let request = format!(
        "GET {path} HTTP/1.1\r\nhost: {host}\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\
         sec-websocket-key: AAAAAAAAAAAAAAAAAAAAAA==\r\nsec-websocket-version: 13\r\n\
         sec-websocket-extensions: permessage-deflate\r\n{extra}\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write upgrade");
    read_head(stream).await
}

/// Read until `len` bytes are buffered in `buffer`.
pub async fn read_exact_into<S: AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    len: usize,
) {
    while buffer.len() < len {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await.expect("read");
        assert_ne!(
            read,
            0,
            "stream closed after {} of {len} bytes",
            buffer.len()
        );
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Read an HTTP head; returns it and any bytes read past the blank line.
pub async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            return (String::from_utf8(buffer).expect("utf8 head"), rest);
        }
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).await.expect("read head");
        assert_ne!(read, 0, "closed before the end of the head");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Encode one WebSocket frame (RFC 6455). Client frames are masked.
pub fn frame(first_byte: u8, payload: &[u8], masked: bool) -> Vec<u8> {
    let mut out = vec![first_byte];
    let mask_bit = if masked { 0x80 } else { 0 };
    match payload.len() {
        len @ 0..=125 => out.push(mask_bit | len as u8),
        len @ 126..=0xFFFF => {
            out.push(mask_bit | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            out.push(mask_bit | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    if masked {
        let key = [0x37, 0xfa, 0x21, 0x3d];
        out.extend_from_slice(&key);
        out.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, byte)| byte ^ key[i % 4]),
        );
    } else {
        out.extend_from_slice(payload);
    }
    out
}

/// Whether `head` has a `name: value` line matching `line`. The name matches
/// case-insensitively; the trimmed value must match exactly.
pub fn head_has(head: &str, line: &str) -> bool {
    let Some((name, value)) = line.split_once(':') else {
        return false;
    };
    head.lines().any(|candidate| {
        candidate
            .split_once(':')
            .is_some_and(|(candidate_name, candidate_value)| {
                candidate_name.trim().eq_ignore_ascii_case(name.trim())
                    && candidate_value.trim() == value.trim()
            })
    })
}

pub mod barrier_fault;
#[cfg(unix)]
pub mod channel;

pub(crate) mod fixture_args;
pub mod fixture_isolation;
pub mod gw2_harness;

#[cfg(unix)]
pub(crate) mod rest_fixture;
