//! The public listeners' bind and connection layer: the accept loops, each connection's first-byte
//! and TLS preauthentication, the HTTP/1 service, and the shutdown signal that stops them.

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Body;
use gobby_core::bootstrap::TlsMode;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

use super::{TARGET, drain};
use crate::front_door::FrontDoor;
#[cfg(any(unix, windows))]
use crate::lifecycle::stop::control::StopControl;
#[cfg(any(unix, windows))]
use crate::lifecycle::worker_handshake::RunnerMode;

/// How long an accepted connection may take to send its first byte and, for
/// TLS, finish the handshake before it is dropped.
const PREAUTH_DEADLINE: Duration = Duration::from_secs(10);

/// First byte of a TLS record carrying a handshake (a ClientHello).
const TLS_HANDSHAKE: u8 = 0x16;

/// Pause after a transient accept failure so descriptors or buffers can drain.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// Minimum spacing between transient accept-failure warnings.
const ACCEPT_WARNING_INTERVAL: Duration = Duration::from_secs(10);

pub(super) async fn bind_listeners(
    host: &str,
    port: u16,
    tls_mode: TlsMode,
) -> Result<Vec<TcpListener>> {
    let addr = bind_addr(host, port).await?;
    // The bootstrap reader accepts a plaintext `localhost` by name; the resolver can answer it
    // with any address.
    if tls_mode == TlsMode::Off && !plaintext_allowed(addr.ip()) {
        anyhow::bail!(
            "refusing to bind {host}:{port} at {addr}: with front_door.tls.mode off, the front \
             door binds only a loopback address"
        );
    }
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {host}:{port}"))?;
    let bound = listener
        .local_addr()
        .context("bound listener has no address")?;
    let mut listeners = vec![listener];
    if let Some(companion) = companion_addr(bound) {
        let listener = TcpListener::bind(companion)
            .await
            .with_context(|| format!("failed to bind the loopback companion {companion}"))?;
        listeners.push(listener);
    }
    Ok(listeners)
}

/// The loopback address of the same family and port a concrete non-loopback
/// bind adds. A wildcard or loopback bind already accepts loopback and gets none.
pub fn companion_addr(bound: SocketAddr) -> Option<SocketAddr> {
    let ip = bound.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        return None;
    }
    let loopback = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    Some(SocketAddr::new(loopback, bound.port()))
}

/// Derive the worker's dial address from the bound public HTTP sockets.
pub(super) fn native_external_worker_addr(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> Option<SocketAddr> {
    addresses.into_iter().find_map(|mut address| {
        if address.ip().is_unspecified() {
            address.set_ip(match address.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            });
        }
        address.ip().is_loopback().then_some(address)
    })
}

/// Whether a connection that did not open with a TLS handshake may be served
/// in plaintext: only from loopback, counting IPv4-mapped IPv6 peers.
pub fn plaintext_allowed(peer: IpAddr) -> bool {
    peer.to_canonical().is_loopback()
}

/// The address `host` binds, chosen as the Python daemon's uvicorn chooses it: an
/// IPv6 literal binds IPv6 and anything else binds IPv4, so `localhost` is
/// `127.0.0.1` even where the resolver lists `::1` first.
pub(super) async fn bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let ipv6 = host.contains(':');
    tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("failed to resolve bind host {host}"))?
        .find(|addr| addr.is_ipv6() == ipv6)
        .with_context(|| {
            let family = if ipv6 { "IPv6" } else { "IPv4" };
            format!("bind host {host} has no {family} address")
        })
}

/// Accept failures caused by resource exhaustion or one aborted connection; the
/// listener itself is still usable, so the loop backs off and keeps accepting.
fn transient_accept_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS)
    ) {
        return true;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::OutOfMemory
    )
}

/// The accept half of a listener; tests substitute one that injects errors.
pub(super) trait AcceptSource: Send + 'static {
    fn accept(&self) -> impl Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + Send;
}

impl AcceptSource for TcpListener {
    fn accept(&self) -> impl Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + Send {
        TcpListener::accept(self)
    }
}

/// Serve prepared backend or node doors on their public listeners.
pub async fn serve_doors(
    doors: Vec<(TcpListener, FrontDoor)>,
    tls: Option<Arc<ServerConfig>>,
    mut heartbeat: crate::heartbeat::HeartbeatHost,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    heartbeat.start()?;
    let acceptor = tls.map(TlsAcceptor::from);
    let mut accept_loops = JoinSet::new();
    for (listener, door) in doors {
        accept_loops.spawn(accept(listener, door, acceptor.clone()));
    }
    let result = tokio::select! {
        () = shutdown => Ok(()),
        Some(finished) = accept_loops.join_next() => {
            match finished {
                Ok(result) => result,
                Err(error) => Err(error).context("front door accept loop panicked"),
            }
        }
    };
    accept_loops.abort_all();
    heartbeat.stop().await?;
    result
}

/// Accept connections forever. The loop itself never reads: the first-byte
/// peek and TLS handshake run in each connection's own task, under
/// [`PREAUTH_DEADLINE`], so a stalled peer cannot hold up the listener.
pub(super) async fn accept(
    listener: impl AcceptSource,
    front_door: FrontDoor,
    acceptor: Option<TlsAcceptor>,
) -> Result<()> {
    let mut last_warning: Option<std::time::Instant> = None;
    let mut suppressed = 0u64;
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) if transient_accept_error(&error) => {
                if last_warning.is_none_or(|at| at.elapsed() >= ACCEPT_WARNING_INTERVAL) {
                    tracing::warn!(
                        target: TARGET,
                        "gdaemon serve: accept failed, retrying in {}ms \
                         ({suppressed} similar failures suppressed): {error}",
                        ACCEPT_BACKOFF.as_millis()
                    );
                    last_warning = Some(std::time::Instant::now());
                    suppressed = 0;
                } else {
                    suppressed += 1;
                }
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
            Err(error) => return Err(error).context("accept failed"),
        };
        let front_door = front_door.clone();
        let acceptor = acceptor.clone();
        // The connection's own local address, as uvicorn reports the ASGI `server`: on a
        // wildcard bind it is the interface the peer reached, not the listener's address.
        let local = stream.local_addr().ok();
        tokio::spawn(async move {
            let connection = Connection { peer, local };
            let Some(acceptor) = acceptor else {
                return serve_connection(stream, connection, false, front_door).await;
            };
            match tokio::time::timeout(PREAUTH_DEADLINE, preauth(stream, peer, &acceptor)).await {
                Ok(Ok(Preauth::Tls(stream))) => {
                    serve_connection(stream, connection, true, front_door).await
                }
                Ok(Ok(Preauth::Plain(stream))) => {
                    serve_connection(stream, connection, false, front_door).await
                }
                Ok(Ok(Preauth::Refused) | Err(_)) | Err(_) => {}
            }
        });
    }
}

enum Preauth {
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    Plain(TcpStream),
    Refused,
}

async fn preauth(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: &TlsAcceptor,
) -> std::io::Result<Preauth> {
    let mut first = [0_u8; 1];
    if stream.peek(&mut first).await? == 0 {
        return Ok(Preauth::Refused);
    }
    if first[0] == TLS_HANDSHAKE {
        return Ok(Preauth::Tls(Box::new(acceptor.accept(stream).await?)));
    }
    if plaintext_allowed(peer.ip()) {
        Ok(Preauth::Plain(stream))
    } else {
        Ok(Preauth::Refused)
    }
}

/// The two socket addresses of one accepted connection.
#[derive(Clone, Copy)]
struct Connection {
    peer: SocketAddr,
    local: Option<SocketAddr>,
}

async fn serve_connection<S>(stream: S, connection: Connection, https: bool, front_door: FrontDoor)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Connection { peer, local } = connection;
    let deadline = front_door.body_drain();
    // HTTP/1 reads no next request until the previous body is done, so one slot holds
    // every body this connection can have waiting.
    let (unread, mut dropped) = tokio::sync::mpsc::channel::<Incoming>(1);
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let front_door = front_door.clone();
        let expects_continue = request.headers().contains_key(hyper::header::EXPECT);
        let mut request = request.map(|body| {
            if drain::drains(&body, expects_continue) {
                Body::new(drain::DrainOnDrop::new(body, unread.clone()))
            } else {
                Body::new(body)
            }
        });
        if let Some(local) = local {
            request
                .extensions_mut()
                .insert(crate::front_door::browser_testing::LocalAddress(local));
        }
        async move { Ok::<_, Infallible>(front_door.handle(request, peer, https).await) }
    });
    let connection = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    // A dropped body is read here, beside the connection: hyper keeps reading it only
    // while this task polls it, and both end when the connection does.
    let drains = async move {
        while let Some(body) = dropped.recv().await {
            drain::discard(body, deadline).await;
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        _ = connection => {}
        () = drains => {}
    }
}

/// Resolves on SIGTERM or SIGINT, and on SIGHUP under the Rust runner. Every handler is
/// registered when this is called, not when the future is first polled: `serve_doors`
/// spawns the accept loops before it polls its shutdown future, so `/api/health` can answer
/// first, and a signal sent then must not meet the default action, which kills the process
/// before graceful shutdown. A handler that cannot be installed is logged and never fires.
#[cfg(unix)]
pub(super) fn shutdown_signal(mode: RunnerMode) -> impl Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    let interrupt = signal(SignalKind::interrupt());
    let terminate = signal(SignalKind::terminate());
    let hangup = (mode == RunnerMode::Rust).then(|| signal(SignalKind::hangup()));
    async move {
        tokio::select! {
            () = wait_signal("SIGINT", interrupt, async |s| s.recv().await) => {}
            () = wait_signal("SIGTERM", terminate, async |s| s.recv().await) => {}
            () = async {
                match hangup {
                    Some(hangup) => wait_signal("SIGHUP", hangup, async |s| s.recv().await).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
}

/// Resolves with `signal`. With a stop control, which only the Rust runner has here, the
/// signal's stop is reserved and committed first, so its clock starts at the signal's arrival.
#[cfg(any(unix, windows))]
pub(super) async fn signal_stop(signal: impl Future<Output = ()>, control: Option<StopControl>) {
    signal.await;
    if let Some(control) = control {
        control.commit_signal(tokio::time::Instant::now());
    }
}

#[cfg(windows)]
pub(super) fn shutdown_signal(_mode: RunnerMode) -> impl Future<Output = ()> {
    use tokio::signal::windows::{ctrl_c, ctrl_close, ctrl_shutdown};

    let interrupt = ctrl_c();
    let close = ctrl_close();
    let shutdown = ctrl_shutdown();
    async move {
        tokio::select! {
            () = wait_signal("Ctrl-C", interrupt, async |s| s.recv().await) => {}
            () = wait_signal("CTRL_CLOSE", close, async |s| s.recv().await) => {}
            () = wait_signal("CTRL_SHUTDOWN", shutdown, async |s| s.recv().await) => {}
        }
    }
}

#[cfg(any(unix, windows))]
async fn wait_signal<T>(
    name: &str,
    signal: std::io::Result<T>,
    receive: impl AsyncFnOnce(&mut T) -> Option<()>,
) {
    match signal {
        Ok(mut signal) => {
            if receive(&mut signal).await.is_none() {
                std::future::pending::<()>().await;
            }
        }
        Err(error) => {
            tracing::warn!(target: TARGET, signal = name, %error, "shutdown signal registration failed");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod worker_address_tests {
    use super::*;

    #[test]
    fn native_external_worker_dials_the_bound_loopback_address() {
        for (listeners, expected) in [
            (&["127.0.0.2:60887"][..], Some("127.0.0.2:60887")),
            (&["0.0.0.0:60887"][..], Some("127.0.0.1:60887")),
            (&["[::]:60887"][..], Some("[::1]:60887")),
            (
                &["192.0.2.1:60887", "127.0.0.1:60887"][..],
                Some("127.0.0.1:60887"),
            ),
            (&["192.0.2.1:60887"][..], None),
        ] {
            let addresses = listeners.iter().map(|address| address.parse().unwrap());
            assert_eq!(
                native_external_worker_addr(addresses),
                expected.map(|address| address.parse().unwrap()),
                "bound HTTP addresses: {listeners:?}"
            );
        }
    }
}
