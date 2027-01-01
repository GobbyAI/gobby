//! `gdaemon stop-signal`: stops a daemon whose shutdown route answers 503.
//!
//! One fixed connection carries the whole attempt. The process that is signalled is the one
//! that owns the server side of that connection and holds the singleton. With `--force`, a
//! daemon that listens nowhere is signalled on its singleton record alone.
//!
//! One JSON line on stdout reports the [`Outcome`]. Exit 0 means that the daemon stopped or
//! took the stop.

use std::cell::Cell;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use axum::http::header::{AUTHORIZATION, HOST};
use axum::http::{HeaderValue, Request as HttpRequest, Uri};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use gobby_core::activation;
use gobby_core::bootstrap::{read_daemon_endpoint_at, runtime_bootstrap_path};
use gobby_core::daemon_url::{daemon_url_for_runtime, local_daemon_url};
use gobby_core::pid_file::{CheckedDaemonIdentity, ProcessPresence, read_checked_daemon};
use http_body_util::Full;
use serde::Serialize;
use serde_json::Value;
use tokio::time::{Instant, sleep_until, timeout};

use super::Caller;
use super::handoff_guard::hub_guard;
use crate::admin_lifecycle::handoff_guard::PgHandoffGuard;
use crate::admin_lifecycle::ports::{GuardRefusal, HandoffGuard, HandoffGuardPort};
use crate::ai_transport::http1;
use crate::front_door::peer_identity::{ProcessTable, SystemTable, local_tuple, prove_server};
use crate::lifecycle::shutdown_intent::{
    MarkerIntent, MarkerSlot, Published, open_slot, publish_intent,
};
use crate::logging;

/// The time for the daemon to answer the connection and to accept it.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
const ANSWER_BYTES: usize = 64 * 1024;
const TERM_LIMIT: Duration = Duration::from_secs(75);
const KILL_LIMIT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(100);
const RELEASE_LIMIT: Duration = Duration::from_secs(5);

const IDENTITY_CHANGED: &str = "identity_changed";
/// The reason of `prove_server` for a whole scan that finds no owner.
const NO_OWNER: &str = "no_owner";
const NOT_LOOPBACK: &str = "not_loopback";
const CONNECTION_FAILED: &str = "connection_failed";

#[derive(Debug, clap::Args)]
pub struct Options {
    /// The identity that the caller read from the singleton, as JSON.
    #[arg(long, value_parser = parse_identity)]
    identity: CheckedDaemonIdentity,
    /// Interrupt a pending handoff, and signal a daemon that listens nowhere. The daemon's
    /// identity is proven all the same.
    #[arg(long)]
    force: bool,
    /// A start follows, so the stop is recorded as a restart.
    #[arg(long)]
    restart: bool,
}

fn parse_identity(value: &str) -> Result<CheckedDaemonIdentity, String> {
    serde_json::from_str(value).map_err(|_| "expected a daemon identity as JSON".into())
}

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present())
    })
}

/// Stops the daemon when `refusal` admits its caller. [`run`] gives the production check.
pub fn run_admitted(options: Options, refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    if let Some(refusal) = refusal("stop") {
        logging::raw_stderr(refusal);
        return 1;
    }
    // A database or HTTP error stays unlogged: its text can hold the hub's address.
    let outcome =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            perform(&options)
        });
    let Ok(line) = serde_json::to_string(&outcome) else {
        return 1;
    };
    println!("{line}");
    match outcome {
        Outcome::ShuttingDown | Outcome::Signalled | Outcome::Killed => 0,
        _ => 1,
    }
}

fn perform(options: &Options) -> Outcome {
    let refused = |reason| Outcome::Refused { reason };
    let Ok(home) = gobby_core::gobby_home() else {
        return refused("home_unavailable");
    };
    // Only a request needs the key, and `message` refuses without one.
    let credential =
        gobby_core::local_token::read_bootstrap_api_key(&runtime_bootstrap_path(&home))
            .unwrap_or_default();
    let Some(address) = daemon_address(&home) else {
        return refused(NOT_LOOPBACK);
    };
    let (machine, guard) = if options.force {
        None
    } else {
        hub_guard(&home)
    }
    .unzip();
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return refused("runtime_unavailable");
    };
    runtime.block_on(stop(
        &Request {
            address,
            credential: &credential,
            pid_file: &home.join("gobby.pid"),
            machine: machine.as_deref().unwrap_or_default(),
            identity: &options.identity,
            force: options.force,
            restart: options.restart,
        },
        &Ports {
            table: &SystemTable,
            guard: &HubGuard(guard),
            process: &SystemTarget,
            marker: &HomeMarker(&home),
            exit_limit: TERM_LIMIT,
        },
    ))
}

/// The daemon's local address, chosen as `gobby stop` chooses it: a configured address gives
/// the port only on loopback, and otherwise `bootstrap.yaml` does.
fn daemon_address(home: &Path) -> Option<SocketAddr> {
    let endpoint = read_daemon_endpoint_at(&runtime_bootstrap_path(home)).ok()?;
    let port = loopback_address(&daemon_url_for_runtime().ok()?)
        .map_or(endpoint.port, |address| address.port());
    loopback_address(&local_daemon_url(&endpoint.host, port))
}

/// The address that `url` names, unless it is anything but plain HTTP on loopback.
fn loopback_address(url: &str) -> Option<SocketAddr> {
    let uri: Uri = url.parse().ok()?;
    if uri.scheme_str() != Some("http") {
        return None;
    }
    let host = uri.host()?.trim_matches(['[', ']']);
    let ip = if host.eq_ignore_ascii_case("localhost") {
        Ipv4Addr::LOCALHOST.into()
    } else {
        host.parse::<IpAddr>().ok()?
    };
    ip.is_loopback()
        .then(|| SocketAddr::new(ip, uri.port_u16().unwrap_or(80)))
}

/// The hub's handoff lock, or none when the hub is not configured.
struct HubGuard(Option<PgHandoffGuard>);

impl HandoffGuardPort for HubGuard {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        match &self.0 {
            Some(guard) => guard.try_guard(machine_id),
            None => Box::pin(async { Err(GuardRefusal::Unavailable) }),
        }
    }
}

struct SystemTarget;

impl TargetProcess for SystemTarget {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn signal(&self, pid: u32, kill: bool, verify: &dyn Fn() -> bool) -> bool {
        gobby_core::process_identity::signal_verified_unix_process(pid, kill, verify)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn signal(&self, _pid: u32, _kill: bool, _verify: &dyn Fn() -> bool) -> bool {
        false
    }

    fn presence(&self, identity: &CheckedDaemonIdentity) -> ProcessPresence {
        identity.presence()
    }
}

/// The daemon to stop, and what its shutdown route is asked.
pub(crate) struct Request<'a> {
    pub address: SocketAddr,
    /// Empty when no key can be read; then no request is sent.
    pub credential: &'a str,
    pub pid_file: &'a Path,
    pub machine: &'a str,
    pub identity: &'a CheckedDaemonIdentity,
    pub force: bool,
    /// A start follows, so the daemon must record a restart.
    pub restart: bool,
}

/// What the attempt reads and acts on outside its connection.
pub(crate) struct Ports<'a> {
    pub table: &'a dyn ProcessTable,
    pub guard: &'a dyn HandoffGuardPort,
    pub process: &'a dyn TargetProcess,
    pub marker: &'a dyn StopMarker,
    /// How long the signalled process may take to exit.
    pub exit_limit: Duration,
}

pub(crate) trait TargetProcess: Send + Sync {
    /// Sends SIGTERM, or SIGKILL with `kill`, only if `verify` holds immediately before.
    fn signal(&self, pid: u32, kill: bool, verify: &dyn Fn() -> bool) -> bool;
    fn presence(&self, identity: &CheckedDaemonIdentity) -> ProcessPresence;
}

/// The stop record that the signalled daemon and the hooks of running seats read.
pub(crate) trait StopMarker {
    /// Records a stop, or a restart of the whole daemon. Whether the record was written.
    fn publish(&self, restart: bool) -> bool;
}

/// The record in the Gobby home.
pub(crate) struct HomeMarker<'a>(pub &'a Path);

impl StopMarker for HomeMarker<'_> {
    fn publish(&self, restart: bool) -> bool {
        let (source, intent, details) = if restart {
            let scope = ("restart_scope".into(), "supervisor".into());
            let details = serde_json::Map::from_iter([scope]);
            ("cli_restart", MarkerIntent::Restart, Some(details))
        } else {
            ("cli_stop", MarkerIntent::Stop, None)
        };
        // This process makes one stop, so its slot has no other writer.
        let slot = MarkerSlot::new();
        open_slot(&slot, 1);
        matches!(
            publish_intent(self.0, &slot, 1, source, intent, details),
            Ok(Published::Renamed)
        )
    }
}

/// The one line that the caller reads.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// The route took the stop. Nothing was signalled.
    ShuttingDown,
    StopInProgress,
    HandoffPending,
    IdentityChanged,
    /// The process exited after SIGTERM.
    Signalled,
    /// The process exited after SIGKILL.
    Killed,
    /// A signal was sent and the exit is unconfirmed.
    Incomplete,
    /// Nothing was signalled, for this reason.
    Refused {
        reason: &'static str,
    },
}

pub(crate) async fn stop(request: &Request<'_>, ports: &Ports<'_>) -> Outcome {
    match attempt(request, ports).await {
        Ok(outcome) => outcome,
        Err(IDENTITY_CHANGED) => Outcome::IdentityChanged,
        Err(reason) => Outcome::Refused { reason },
    }
}

/// The error is the reason why nothing was signalled.
async fn attempt(request: &Request<'_>, ports: &Ports<'_>) -> Result<Outcome, &'static str> {
    if !request.address.ip().is_loopback() {
        return Err(NOT_LOOPBACK);
    }
    let accept_by = Instant::now() + CONNECT_LIMIT;
    let Some(stream) = dial(request)? else {
        return if request.force {
            signal_without_listener(request, ports).await
        } else {
            Err(CONNECTION_FAILED)
        };
    };
    let endpoints = stream.local_addr().and_then(|client| {
        let server = stream.peer_addr()?;
        stream.set_nonblocking(true)?;
        Ok((client, server))
    });
    let (client, server) = endpoints.map_err(|_| CONNECTION_FAILED)?;
    let connection = local_tuple(client, server).ok_or(NOT_LOOPBACK)?;
    // This handle keeps the connection open until the attempt ends.
    let watched = stream.try_clone().map_err(|_| CONNECTION_FAILED)?;

    let proven = || {
        let holds_record = || holds_record(request);
        prove_server(ports.table, connection, request.identity.pid, holds_record)?;
        // A peek finds nothing to read only while the server's end is open.
        if !watched
            .peek(&mut [0])
            .is_err_and(|error| error.kind() == ErrorKind::WouldBlock)
        {
            return Err("connection_closed");
        }
        if holds_record() {
            Ok(())
        } else {
            Err(IDENTITY_CHANGED)
        }
    };

    let message = message(request)?;
    // Until the daemon accepts the connection, no process owns its end. Nothing is sent before
    // one whole proof holds, and any other doubt ends the attempt.
    while let Err(doubt) = proven() {
        let now = Instant::now();
        if doubt != NO_OWNER || now >= accept_by {
            return Err(doubt);
        }
        sleep_until((now + EXIT_POLL).min(accept_by)).await;
    }
    if let Some(outcome) = ask(stream, message).await? {
        return Ok(outcome);
    }

    let mut held = None;
    if !request.force {
        held = match ports.guard.try_guard(request.machine).await {
            Ok(held) => Some(held),
            Err(GuardRefusal::Blocked(_)) => return Ok(Outcome::HandoffPending),
            Err(GuardRefusal::Unavailable) => return Err("guard_unavailable"),
        };
    }
    let outcome = signal(request, ports, &proven, held.as_mut()).await;
    if let Some(held) = held {
        // Without a confirmed release, the end of the session ends the lock.
        let _ = held.release(Instant::now() + RELEASE_LIMIT).await;
    }
    outcome
}

/// `None` means that nothing listens. Any other failure proves nothing about the listener.
fn dial(request: &Request<'_>) -> Result<Option<TcpStream>, &'static str> {
    match TcpStream::connect_timeout(&request.address, CONNECT_LIMIT) {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => Ok(None),
        Err(_) => Err(CONNECTION_FAILED),
    }
}

/// Without a listener there is no connection to prove, so the singleton record decides alone.
/// It is read after the listener check, and both run again right before SIGTERM.
async fn signal_without_listener(
    request: &Request<'_>,
    ports: &Ports<'_>,
) -> Result<Outcome, &'static str> {
    let proven = || {
        if dial(request)?.is_some() {
            Err("listener_appeared")
        } else if holds_record(request) {
            Ok(())
        } else {
            Err(IDENTITY_CHANGED)
        }
    };
    signal(request, ports, &proven, None).await
}

fn holds_record(request: &Request<'_>) -> bool {
    matches!(
        read_checked_daemon(request.pid_file),
        Ok(Some(current)) if current == *request.identity
    )
}

fn message(request: &Request<'_>) -> Result<HttpRequest<Full<Bytes>>, &'static str> {
    if request.credential.is_empty() {
        return Err("credential_unavailable");
    }
    let mut credential = HeaderValue::try_from(format!("Bearer {}", request.credential))
        .map_err(|_| "credential_unavailable")?;
    credential.set_sensitive(true);
    let identity = serde_json::to_string(request.identity).map_err(|_| "invalid_request")?;
    HttpRequest::post(format!(
        "/api/admin/shutdown/checked?force={}&terminals=false{}",
        request.force,
        if request.restart {
            "&restart_supervisor=true"
        } else {
            ""
        }
    ))
    .header(HOST, request.address.to_string())
    .header(AUTHORIZATION, credential)
    .header("x-gobby-stop-identity", identity)
    .body(Full::default())
    .map_err(|_| "invalid_request")
}

/// Asks the shutdown route once. `None` means that the daemon cannot stop itself.
async fn ask(
    stream: TcpStream,
    message: HttpRequest<Full<Bytes>>,
) -> Result<Option<Outcome>, &'static str> {
    let stream = tokio::net::TcpStream::from_std(stream).map_err(|_| CONNECTION_FAILED)?;
    let answer = timeout(ANSWER_LIMIT, http1(stream, message, ANSWER_BYTES))
        .await
        .map_err(|_| "no_answer")?
        .map_err(|_| "no_answer")?;
    let body: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
    match (answer.status.as_u16(), body["status"].as_str()) {
        (200, Some("shutting_down")) => Ok(Some(Outcome::ShuttingDown)),
        (409, Some("handoff_pending")) => Ok(Some(Outcome::HandoffPending)),
        (409, Some("stop_identity_mismatch")) => Ok(Some(Outcome::IdentityChanged)),
        (503, _) if body["code"] == "shutdown_in_progress" => Ok(Some(Outcome::StopInProgress)),
        (503, _) => Ok(None),
        _ => Err("unexpected_answer"),
    }
}

async fn signal(
    request: &Request<'_>,
    ports: &Ports<'_>,
    proven: &dyn Fn() -> Result<(), &'static str>,
    held: Option<&mut HandoffGuard>,
) -> Result<Outcome, &'static str> {
    let identity = request.identity;
    let doubt = Cell::new("signal_failed");
    let verify = || proven().map_err(|reason| doubt.set(reason)).is_ok();
    // The record must be there when the signal arrives. The signal proves the daemon again.
    proven()?;
    // Hooks lose their grace without a record, but the stop goes on. After a refused signal the
    // record stays, as Python leaves it.
    ports.marker.publish(request.restart);
    if !ports.process.signal(identity.pid, false, &verify) {
        return Err(doubt.get());
    }
    if exits_within(ports, identity, ports.exit_limit).await {
        return Ok(Outcome::Signalled);
    }

    if let Some(held) = held
        && !held.still_held().await
    {
        return Ok(Outcome::Incomplete);
    }
    // A stopping daemon can already have closed the connection and released its singleton, so
    // its PID and birth time decide.
    let same = || ports.process.presence(identity) == ProcessPresence::Same;
    if ports.process.signal(identity.pid, true, &same) {
        if exits_within(ports, identity, KILL_LIMIT).await {
            return Ok(Outcome::Killed);
        }
    } else if ports.process.presence(identity) == ProcessPresence::Gone {
        return Ok(Outcome::Signalled);
    }
    Ok(Outcome::Incomplete)
}

async fn exits_within(
    ports: &Ports<'_>,
    identity: &CheckedDaemonIdentity,
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if ports.process.presence(identity) == ProcessPresence::Gone {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        sleep_until((now + EXIT_POLL).min(deadline)).await;
    }
}

#[cfg(test)]
#[path = "stop_signal/tests.rs"]
mod tests;
