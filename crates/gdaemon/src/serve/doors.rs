//! Door serving: each listener's front door, the accept loop, the pre-authentication peek and
//! handshake, the per-connection HTTP service, and the process signal wait.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

use super::{
    ACCEPT_BACKOFF, ACCEPT_WARNING_INTERVAL, AcceptSource, PREAUTH_DEADLINE, PublicListener,
    TARGET, TLS_HANDSHAKE, plaintext_allowed, transient_accept_error,
};
use crate::front_door::auth::AuthState;
use crate::front_door::compare::CompareLog;
use crate::front_door::health::BackendState;
use crate::front_door::routes::{FAMILIES, RouteTable};
use crate::front_door::{FrontDoor, FrontDoorState};
#[cfg(any(unix, windows))]
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::nodes::NativeRoutes;
use crate::startup::StartForm;
use crate::websocket::transport::NativeWs;

/// Serve every listener until `shutdown` resolves. With `tls`, a connection
/// opening with a TLS handshake is served over TLS from any peer, and any
/// other connection is served in plaintext only to a loopback peer.
pub async fn serve(
    listeners: Vec<PublicListener>,
    routes: &BTreeMap<String, RouteBackend>,
    tls: Option<Arc<ServerConfig>>,
    auth: Arc<AuthState>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let shared = ListenerShared {
        families: FAMILIES,
        ..ListenerShared::default()
    };
    serve_with_runtime(listeners, routes, tls, auth, shared, shutdown).await
}

/// What `run` adds to every listener's [`FrontDoorState`]; `serve` sets only `families`.
#[derive(Default)]
pub(super) struct ListenerShared {
    pub(super) admission: Option<crate::front_door::admission::AdmissionHandle>,
    #[cfg(unix)]
    pub(super) runtime: Option<Arc<crate::state::RuntimeState>>,
    pub(super) native: NativeRoutes,
    pub(super) compare_log: Option<Arc<CompareLog>>,
    pub(super) families: &'static [&'static dyn RouteFamily<FrontDoorState>],
    /// One transport shared by every listener; drained after the doors stop.
    pub(super) native_ws: Option<NativeWs>,
    /// The process's family context; without one each door keeps the unconfigured one.
    pub(super) context: Option<Arc<FamilyContext>>,
    /// The start form each listener's proxy client is built for; `None` keeps the worker's.
    pub(super) start_form: Option<StartForm>,
}

pub(super) async fn serve_with_runtime(
    listeners: Vec<PublicListener>,
    routes: &BTreeMap<String, RouteBackend>,
    tls: Option<Arc<ServerConfig>>,
    auth: Arc<AuthState>,
    shared: ListenerShared,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let mut doors = Vec::with_capacity(listeners.len());
    for PublicListener {
        listener,
        backend,
        ws_listener,
    } in listeners
    {
        let mut state = FrontDoorState {
            admission: shared.admission.clone(),
            #[cfg(unix)]
            runtime: shared.runtime.clone(),
            native: shared.native.clone(),
            compare_log: shared.compare_log.clone(),
            ws_listener,
            ..FrontDoorState::new(backend, BackendState::Down, auth.clone())
        };
        if let Some(native_ws) = &shared.native_ws {
            state.native_ws = native_ws.clone();
        }
        if let Some(context) = &shared.context {
            state.context = Arc::clone(context);
        }
        if let Some(form) = shared.start_form {
            state.client = crate::front_door::proxy::client_for(form);
        }
        let table = RouteTable::new(shared.families, routes, &state);
        doors.push((listener, FrontDoor::new(state, table)));
    }
    let result = serve_doors(doors, tls, crate::heartbeat::HeartbeatHost::new(), shutdown).await;
    if let Some(native_ws) = &shared.native_ws {
        native_ws.shutdown().await;
    }
    result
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
        tokio::spawn(async move {
            let Some(acceptor) = acceptor else {
                return serve_connection(stream, peer, false, front_door).await;
            };
            match tokio::time::timeout(PREAUTH_DEADLINE, preauth(stream, peer, &acceptor)).await {
                Ok(Ok(Preauth::Tls(stream))) => {
                    serve_connection(stream, peer, true, front_door).await
                }
                Ok(Ok(Preauth::Plain(stream))) => {
                    serve_connection(stream, peer, false, front_door).await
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

async fn serve_connection<S>(stream: S, peer: SocketAddr, https: bool, front_door: FrontDoor)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
        let front_door = front_door.clone();
        async move { Ok::<_, Infallible>(front_door.handle(request.map(Body::new), peer, https).await) }
    });
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

#[cfg(unix)]
pub(super) async fn shutdown_signal(mode: RunnerMode) {
    use tokio::signal::unix::{SignalKind, signal};

    tokio::select! {
        () = wait_ctrl_c() => {}
        () = wait_signal("SIGTERM", signal(SignalKind::terminate()), async |s| s.recv().await) => {}
        // A disabled select arm still constructs its future. Register only when polled.
        () = async {
            wait_signal("SIGHUP", signal(SignalKind::hangup()), async |s| s.recv().await).await;
        }, if mode == RunnerMode::Rust => {}
    }
}

#[cfg(windows)]
#[allow(dead_code, reason = "Windows serve has no configured supervisor yet")]
pub(super) async fn shutdown_signal(_mode: RunnerMode) {
    use tokio::signal::windows::{ctrl_close, ctrl_shutdown};

    tokio::select! {
        () = wait_ctrl_c() => {}
        () = wait_signal("CTRL_CLOSE", ctrl_close(), async |s| s.recv().await) => {}
        () = wait_signal("CTRL_SHUTDOWN", ctrl_shutdown(), async |s| s.recv().await) => {}
    }
}

#[cfg(any(unix, windows))]
async fn wait_ctrl_c() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        disable_signal("Ctrl-C", error).await;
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
        Err(error) => disable_signal(name, error).await,
    }
}

#[cfg(any(unix, windows))]
async fn disable_signal(signal: &str, error: std::io::Error) {
    tracing::warn!(target: TARGET, signal, %error, "shutdown signal registration failed");
    std::future::pending::<()>().await;
}
