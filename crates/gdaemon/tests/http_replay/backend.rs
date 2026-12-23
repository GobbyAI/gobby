//! Driver backend selection and the compare listener.
//!
//! The driver passes each family's backend to the listener as a constructor argument, in the
//! `front_door.routes` map that `RouteTable::new` reads. The compare listener is built from the
//! crate's public pieces (`FrontDoorState`, `CompareLog`, `RouteTable`, `FrontDoor`,
//! `serve_doors`), not from `serve.rs`, so it dispatches the way a daemon does.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::admission::agent::AgentAuthority;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::request_path::DecodedPath;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::heartbeat::HeartbeatHost;
use gobby_daemon::serve::serve_doors;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::differential::RecordedTarget;

const TIMEOUT: Duration = Duration::from_secs(10);
/// The answer of the test-only family's one native route.
const NATIVE_ANSWER: &str = "native-answer";
/// The answer of the stub backend that every proxied request reaches.
const STUB_ANSWER: &str = "stub-answer";
/// The outcome name a differential run writes when the family has no native backend.
pub const NO_NATIVE_BACKEND: &str = "no-native-backend";

/// Method and path of each request a stub backend received, in arrival order.
pub type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A test-only family under `/probe`. Its one native route answers `native-answer`; every
/// other probe path has no native handler, so it falls through to the proxy. The prefix is
/// outside the protected prefixes, so a case sent with no credential is served natively.
pub struct Probe;

impl RouteFamily<FrontDoorState> for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/probe"]
    }
    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route("/probe/native", get(|| async { NATIVE_ANSWER }))
    }
}

/// The probe family as a registry entry, for `start_listener` and `native_family`.
pub static PROBE: Probe = Probe;

/// The `front_door.routes` map a listener reads: each named family's backend. A family the map
/// does not name takes its compiled `default_backend`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Backends(BTreeMap<String, RouteBackend>);

impl Backends {
    /// Every family proxied, with `family` and `path_owner` named. A case may request a path
    /// another family owns, so the family whose prefix owns the request path (see
    /// [`Door::path_owner`]) is proxied too, whatever its compiled default. The admin lifecycle
    /// and startup progress rows follow the compiled runner default, so they are native unless
    /// the map names them.
    pub fn all_proxied(family: &str, path_owner: Option<&str>) -> Self {
        let family = match family {
            "terminal_gap" => "terminal_ws",
            family => family,
        };
        Self::new(
            [family, "admin_lifecycle", "startup_progress"]
                .into_iter()
                .chain(path_owner)
                .map(|name| (name, RouteBackend::Proxy)),
        )
    }

    pub fn new<'a>(entries: impl IntoIterator<Item = (&'a str, RouteBackend)>) -> Self {
        Self(
            entries
                .into_iter()
                .map(|(name, backend)| (name.to_owned(), backend))
                .collect(),
        )
    }

    pub fn routes(&self) -> &BTreeMap<String, RouteBackend> {
        &self.0
    }
}

/// A differential run has no native backend to compare with: no registry family has the name.
#[derive(Debug, PartialEq, Eq)]
pub struct NoNativeBackend {
    pub family: String,
}

impl NoNativeBackend {
    /// The explicit outcome name the differential run records (never `skipped`, never `match`).
    pub fn outcome(&self) -> &'static str {
        NO_NATIVE_BACKEND
    }
}

/// The native family a differential run compares `family` against: the entry named `family`.
pub fn native_family<'a>(
    families: &[&'a dyn RouteFamily<FrontDoorState>],
    family: &str,
) -> Result<&'a dyn RouteFamily<FrontDoorState>, NoNativeBackend> {
    families
        .iter()
        .copied()
        .find(|entry| entry.name() == family)
        .ok_or_else(|| NoNativeBackend {
            family: family.to_owned(),
        })
}

/// Serves `families` with `backends` on a fresh loopback port. Proxied legs go to `target`,
/// and compare outcomes are logged under `home`. Returns the listener's address.
pub async fn start_listener(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    backends: &Backends,
    target: SocketAddr,
    home: &Path,
) -> SocketAddr {
    start_listener_task(families, backends, target, home)
        .await
        .0
}

/// As [`start_listener`], and also returns the task that serves the listener, so a caller
/// that starts many listeners can stop each one.
pub async fn start_listener_task(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    backends: &Backends,
    target: SocketAddr,
    home: &Path,
) -> (SocketAddr, JoinHandle<()>) {
    start_door_task(&Door::of(families), backends, target, home).await
}

/// An agent bearer a door presents, with what its admission verifies it against: the Gobby
/// home holding the capability signing key the bearer was signed with, and the hub state its
/// capability's liveness and identity headers are read from.
#[derive(Clone)]
pub struct AgentBearer {
    pub home: PathBuf,
    pub authority: Arc<dyn AgentAuthority>,
    /// The `authorization` header value.
    pub bearer: String,
    /// The identity headers the recorder sent beside the bearer, naming its claims.
    pub identity: Vec<(&'static str, String)>,
}

/// The bearer credential an HTTP case sent through a door carries. A door that proxies the
/// request whole needs none; one that authenticates the request itself needs the credential
/// the recorder presented, which the driver mints in its place.
#[derive(Clone, Default)]
pub enum Presents {
    /// The case's own headers, unchanged.
    #[default]
    AsRecorded,
    /// The replay key, which the door's authentication resolves, as the recorder's request
    /// carried its bootstrap key.
    ReplayKey,
    /// An agent bearer, which the door's admission verifies.
    Agent(AgentBearer),
}

/// The route families a driver listener is built from, the family context its state holds,
/// and the credential an HTTP case sent through it presents: [`Door::compiled`] is the
/// compiled route families over the default context presenting each case as recorded, the
/// door every replay uses unless its caller names another.
#[derive(Clone)]
pub struct Door {
    pub families: Vec<&'static dyn RouteFamily<FrontDoorState>>,
    pub context: Option<Arc<FamilyContext>>,
    pub presents: Presents,
}

impl Door {
    /// The compiled route families over the default family context.
    pub fn compiled() -> Self {
        Self::of(FAMILIES)
    }

    /// The family of this door whose route prefix owns a case's recorded `path`: among the
    /// door's families, a prefix owns the path itself and every path below it on a whole
    /// segment, and the longest owning prefix wins. As the route table's prefix lookup does,
    /// it reads the decoded path and ignores any query. It covers prefixes only: claim rows
    /// and the door's pinned native surfaces are not consulted.
    pub fn path_owner(&self, path: &str) -> Option<&'static str> {
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        let decoded = DecodedPath::decode(path);
        let path = decoded.as_str();
        self.families
            .iter()
            .filter_map(|family| {
                family
                    .prefixes()
                    .iter()
                    .filter(|prefix| {
                        path.strip_prefix(**prefix)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    })
                    .map(|prefix| prefix.len())
                    .max()
                    .map(|len| (len, family.name()))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, name)| name)
    }

    /// `families` over the default family context, presenting each case as recorded.
    pub fn of(families: &[&'static dyn RouteFamily<FrontDoorState>]) -> Self {
        Self {
            families: families.to_vec(),
            context: None,
            presents: Presents::AsRecorded,
        }
    }

    /// The `authorization` header an HTTP case sent through this door carries in place of its
    /// own, if any.
    pub fn bearer(&self) -> Option<String> {
        match &self.presents {
            Presents::AsRecorded => None,
            Presents::ReplayKey => Some(super::mcp_session::replay_bearer()),
            Presents::Agent(agent) => Some(agent.bearer.clone()),
        }
    }
}

/// As [`start_listener_task`], for the families and family context of `door`, resolving the
/// replay key or verifying the agent bearer the door presents.
pub async fn start_door_task(
    door: &Door,
    backends: &Backends,
    target: SocketAddr,
    home: &Path,
) -> (SocketAddr, JoinHandle<()>) {
    let resolver =
        matches!(door.presents, Presents::ReplayKey).then(super::mcp_session::replay_resolver);
    let auth = Arc::new(
        AuthState::new("driver-secret".into(), resolver, driver_bootstrap(home)).expect("auth"),
    );
    let mut state = FrontDoorState::new(target, BackendState::Down, auth);
    if let Presents::Agent(agent) = &door.presents {
        state = state
            .with_credential_home(agent.home.clone())
            .with_agent_authority(Arc::clone(&agent.authority));
    }
    if let Some(context) = &door.context {
        state.context = Arc::clone(context);
    }
    state.compare_log = Some(Arc::new(CompareLog::open(home).expect("compare log")));
    let table = RouteTable::new(&door.families, backends.routes(), &state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("listener addr");
    let door = FrontDoor::new(state, table);
    let task = tokio::spawn(async move {
        let doors = vec![(listener, door)];
        let _ = serve_doors(doors, None, HeartbeatHost::new(), std::future::pending()).await;
    });
    (addr, task)
}

/// The listener's bootstrap file under `home`, written once with a run-generated `api_key`, as a
/// daemon's home holds one: the front door keys its native interactive challenge proof from it.
fn driver_bootstrap(home: &Path) -> std::path::PathBuf {
    let path = home.join("bootstrap.yaml");
    if !path.exists() {
        let key = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        std::fs::write(&path, format!("api_key: {key}\n")).expect("write the driver bootstrap");
    }
    path
}

/// The tasks of one leg. Dropping the leg stops them, so no listener outlives its request, and
/// the listener's proxy pool hangs up its backend connections while the test still runs (a
/// connection still open when the process exits is closed from both ends at once, which leaves
/// its ports in TIME_WAIT).
pub struct Leg(pub Vec<JoinHandle<()>>);

impl Leg {
    /// Stop the leg's tasks, then `target`: the listener's proxy pool hangs up first, so the
    /// target's connections close, and the target's accept error or a serve error of one of
    /// its connections fails the leg.
    pub async fn stop(self, target: Option<RecordedTarget>) -> std::io::Result<()> {
        drop(self);
        match target {
            Some(target) => target.stop().await,
            None => Ok(()),
        }
    }
}

impl Drop for Leg {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// A stub Python backend: answers every request with `stub-answer` and records its method and
/// path before answering.
pub async fn stub_target() -> (SocketAddr, Seen) {
    let (addr, seen, _task) = stub_target_task().await;
    (addr, seen)
}

/// As [`stub_target`], and also returns the task that accepts connections, so a caller that starts
/// many stubs can stop each one.
pub async fn stub_target_task() -> (SocketAddr, Seen, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let log = log.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let _ = body.collect().await;
                        log.lock()
                            .expect("seen")
                            .push((parts.method.to_string(), parts.uri.path().to_owned()));
                        let answer = Bytes::from_static(STUB_ANSWER.as_bytes());
                        // The native probe answers as text, so the stub carries the same type.
                        let response = Response::builder()
                            .header("content-type", "text/plain; charset=utf-8")
                            .body(Full::new(answer))
                            .expect("stub response");
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen, task)
}

/// A relay between the front door and a WS stub. It forwards the upgrade head unchanged, passes
/// each later client chunk through `rewrite_client`, and after the stub's end of stream waits
/// `late_delay` and writes `late_reply` to the client.
#[derive(Debug, Clone, Default)]
pub struct WsHop {
    /// Rewrites each client chunk after the upgrade head. `None` forwards the client bytes as sent.
    pub rewrite_client: Option<fn(&mut [u8])>,
    /// Bytes written to the client after the stub's reply and its end of stream. Empty writes
    /// nothing.
    pub late_reply: Vec<u8>,
    /// The wait between the stub's end of stream and the late write. `None` waits [`LATE_DELAY`].
    pub late_delay: Option<Duration>,
    /// Keeps the hop's write half to the stub open after the client's end of stream, so the
    /// stub's client leg never ends. `false` forwards the client's end of stream.
    pub hold_client_leg: bool,
}

/// The delay between the stub's end of stream and the hop's late write.
const LATE_DELAY: Duration = Duration::from_millis(50);

/// Starts a hop to `backend` for one connection and returns the address the front door should
/// dial instead. The upgrade head crosses unchanged; the client bytes after it pass through
/// `rewrite_client` chunk by chunk; the backend's bytes cross unchanged, and `late_reply` follows
/// them after the backend's end of stream and the hop's `late_delay` ([`LATE_DELAY`] when it is
/// `None`), before the client leg closes.
pub async fn start_ws_hop(backend: SocketAddr, hop: &WsHop) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hop");
    let addr = listener.local_addr().expect("hop addr");
    let hop = hop.clone();
    tokio::spawn(async move {
        let Ok((inbound, _)) = listener.accept().await else {
            return;
        };
        let Ok(outbound) = TcpStream::connect(backend).await else {
            return;
        };
        let (mut front_read, mut front_write) = inbound.into_split();
        let (mut back_read, mut back_write) = outbound.into_split();
        let rewrite = hop.rewrite_client;
        let hold = hop.hold_client_leg;
        tokio::spawn(async move {
            let (head, rest) = crate::common::read_head(&mut front_read).await;
            if back_write.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let mut pending = rest;
            loop {
                if !pending.is_empty() {
                    if let Some(rewrite) = rewrite {
                        rewrite(&mut pending);
                    }
                    if back_write.write_all(&pending).await.is_err() {
                        return;
                    }
                }
                let mut chunk = [0_u8; 4096];
                match front_read.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => pending = chunk[..read].to_vec(),
                }
            }
            if hold {
                // The write half stays open until the test's runtime drops this task.
                std::future::pending::<()>().await;
            }
            let _ = back_write.shutdown().await;
        });
        let late = hop.late_reply;
        let delay = hop.late_delay.unwrap_or(LATE_DELAY);
        tokio::spawn(async move {
            let mut chunk = [0_u8; 4096];
            loop {
                match back_read.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if front_write.write_all(&chunk[..read]).await.is_err() {
                            return;
                        }
                    }
                }
            }
            // The stub's reply has crossed; the late bytes follow it, before the client leg closes.
            if !late.is_empty() {
                tokio::time::sleep(delay).await;
                if front_write.write_all(&late).await.is_err() {
                    return;
                }
            }
            let _ = front_write.shutdown().await;
        });
    });
    addr
}

/// One `GET` over a fresh connection; returns the status code and the body text.
pub async fn get_text(addr: SocketAddr, path: &str) -> (u16, String) {
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await.expect("connect listener");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read response");
        String::from_utf8(raw).expect("utf-8 response")
    };
    let text = tokio::time::timeout(TIMEOUT, exchange)
        .await
        .expect("GET timed out");
    let (head, body) = text.split_once("\r\n\r\n").expect("header end");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status code");
    (status, body.to_owned())
}

/// The compare records the listener wrote under `home`.
pub fn read_records(home: &Path) -> Vec<Record> {
    std::fs::read_to_string(log_path(home))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("record line"))
        .collect()
}

#[tokio::test]
async fn backend_per_family_comes_from_the_constructor() {
    let (target, seen) = stub_target().await;
    let cases = [
        (
            Backends::new([("probe", RouteBackend::Native)]),
            NATIVE_ANSWER,
            0,
        ),
        (
            Backends::new([("probe", RouteBackend::Proxy)]),
            STUB_ANSWER,
            1,
        ),
        // A family the map does not name takes its default backend, which is Proxy.
        (Backends::default(), STUB_ANSWER, 1),
    ];
    for (backends, body, stub_requests) in cases {
        let home = tempfile::tempdir().expect("home");
        let addr = start_listener(&[&PROBE], &backends, target, home.path()).await;
        seen.lock().expect("seen").clear();

        let (status, text) = get_text(addr, "/probe/native").await;
        assert_eq!((status, text.as_str()), (200, body), "{backends:?}");
        assert_eq!(
            seen.lock().expect("seen").len(),
            stub_requests,
            "{backends:?}"
        );
    }
}

#[tokio::test]
async fn get_makes_two_stub_requests_and_records_match() {
    let (target, seen) = stub_target().await;
    let home = tempfile::tempdir().expect("home");
    let backends = Backends::new([("probe", RouteBackend::Compare)]);
    let addr = start_listener(&[&PROBE], &backends, target, home.path()).await;

    // The probe has no handler for this path, so the native leg falls through to the same stub.
    let (status, text) = get_text(addr, "/probe/shared").await;
    assert_eq!((status, text.as_str()), (200, STUB_ANSWER));
    let requests = seen.lock().expect("seen").clone();
    let get = ("GET".to_owned(), "/probe/shared".to_owned());
    assert_eq!(requests, vec![get.clone(), get], "both legs reach the stub");

    let records = read_records(home.path());
    assert_eq!(records.len(), 1, "one compare record per GET");
    assert_eq!(records[0].family, "probe");
    assert_eq!(records[0].outcome, Outcome::Match);
}

#[tokio::test]
async fn a_comms_and_voice_paths_reach_the_proxy_beside_the_native_families() {
    // Neither path belongs to a native family, so both fall through to the proxy's stub backend.
    let (target, seen) = stub_target().await;
    let home = tempfile::tempdir().expect("home");
    let addr = start_listener(FAMILIES, &Backends::default(), target, home.path()).await;

    let (status, text) = get_text(addr, "/api/comms/channels").await;
    assert_eq!((status, text.as_str()), (200, STUB_ANSWER));
    let (status, text) = get_text(addr, "/api/voice/status").await;
    assert_eq!((status, text.as_str()), (200, STUB_ANSWER));

    let get = |path: &str| ("GET".to_owned(), path.to_owned());
    let requests = seen.lock().expect("seen").clone();
    assert_eq!(
        requests,
        vec![get("/api/comms/channels"), get("/api/voice/status")],
        "both paths reach the stub"
    );
}

#[test]
fn differential_without_a_native_family_is_no_native_backend() {
    assert!(
        native_family(FAMILIES, "health").is_ok(),
        "health has a native family"
    );
    assert!(
        native_family(&[&PROBE], "probe").is_ok(),
        "the probe is passed by constructor"
    );
    let Err(missing) = native_family(FAMILIES, "missing-family") else {
        panic!("no registry family is named missing-family");
    };
    assert_eq!(missing.outcome(), "no-native-backend");
}
