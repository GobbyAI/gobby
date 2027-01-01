//! Public WebSocket connections, relayed over private legs to the Python bridge or
//! driven natively with no leg.
//!
//! In the default bridged form a public upgrade is admitted only when the bridge's
//! first private frame is `bridge_ready` for the current generation. An admitted
//! connection registers with the broker under the binding lock, and its pump relays
//! frames both ways until either side ends. The leg-free form decides the upgrade with
//! Python's entry semantics and never dials or consults a binding.

use std::collections::HashMap;
use std::future::pending;
use std::net::SocketAddr;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::COOKIE;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use futures_util::future::{Fuse, FusedFuture};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{FutureExt, StreamExt};
use gobby_terminals::write_api::TokenSlot;
use gobby_terminals::ws::TerminalHandle;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, Interval, interval_at, sleep_until, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};

use gobby_core::admission::Caller;

use super::admission::Refused;
use super::broker::{Batch, BroadcastBroker, ConnectionId, MAX_QUEUED_BYTES, Registration};
use super::connection::{Connection, ConnectionRuntime, Enrollment};
use super::dispatch;
use super::lifetime::{Credential, Lifetime};
use super::registry::WsRegistry;
use super::subscriptions::EntryMode;
use super::transport_support::{
    canonical, close_after_upgrade, close_frame, close_leg, close_unregistered, handshake,
    is_loopback, same_bytes,
};
use crate::front_door::health::{BackendState, unavailable, unavailable_with_admission};
use crate::front_door::worker_admission::{self, AdmissionHandle, LegFence};
use crate::lifecycle::backend::BackendStatus;
mod worker;
use crate::nodes::channel::ChannelTiming;

use leg_free::refuse;

#[path = "bridged.rs"]
mod bridged;
#[path = "leg_free.rs"]
mod leg_free;
#[path = "restamp.rs"]
pub(super) mod restamp;

/// Connect, handshake and the first private frame share this budget.
const READY_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_PATH: &str = "/_gobby/ws/bridge";

pub(super) const RESTART: &str = "Service restart";
pub(super) const SHUTDOWN: &str = "Server shutting down";
const UNAVAILABLE: &str = "WebSocket server unavailable";
const BRIDGE_GONE: &str = "Bridge unavailable";
const TOO_BIG: &str = "Message too big";
const KEEPALIVE: &str = "keepalive ping timeout";

/// Public request headers copied to the bridge, first value only. `leg_request` joins
/// every Cookie header separately.
const FORWARDED: [&str; 7] = [
    "authorization",
    "x-gobby-break-glass",
    "origin",
    "user-agent",
    "x-gobby-user-id",
    "x-gobby-machine-id",
    "x-gobby-key-id",
];

pub(super) type Public = WebSocketStream<TokioIo<Upgraded>>;
pub(super) type Bridge = WebSocketStream<TcpStream>;

/// Where a test can park one request before it commits.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Site {
    /// After a public upgrade is ready, before registration takes the lock.
    Register,
    /// After a bind is proven and validated, before it takes the lock.
    Bind,
    /// After a publish is proven and validated, before it takes the lock.
    Publish,
    /// After the backend watcher applied one status change.
    BackendChecked,
}

/// A parked request: `arrived` resolves once it reaches its site, and
/// `release` lets it continue.
#[doc(hidden)]
pub struct Held {
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl Held {
    pub async fn arrived(&mut self) {
        let _ = (&mut self.arrived).await;
    }

    pub fn release(self) {
        let _ = self.release.send(());
    }
}

struct Gate {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// Message and keepalive bounds shared by the configured server and the Python bind request.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub(super) max_message_size: NonZeroUsize,
    ping_interval: NonZeroU64,
    ping_timeout: NonZeroU64,
}

impl Settings {
    pub(crate) fn from_epoch(
        epoch: &gobby_core::family::ConfigEpoch,
    ) -> anyhow::Result<Option<Self>> {
        use gobby_core::config::exact_key_default;

        let section = epoch.section("websocket");
        let get = |field: &str| {
            section
                .get(field)
                .or_else(|| exact_key_default(&format!("websocket.{field}")))
        };
        match get("enabled").and_then(Value::as_bool) {
            Some(false) => return Ok(None),
            Some(true) => {}
            None => anyhow::bail!("websocket.enabled must be a boolean"),
        }
        let seconds = |field: &str| {
            get(field)
                .and_then(Value::as_u64)
                .and_then(NonZeroU64::new)
                .ok_or_else(|| anyhow::anyhow!("websocket.{field} must be a positive integer"))
        };
        Ok(Some(Self {
            max_message_size: NonZeroUsize::new(5 * 1024 * 1024).expect("positive message limit"),
            ping_interval: seconds("ping_interval")?,
            ping_timeout: seconds("ping_timeout")?,
        }))
    }
}

struct Keepalive {
    tick: Interval,
    pong_timeout: Duration,
    deadline: Option<Instant>,
}

impl Keepalive {
    fn new(settings: Settings) -> Self {
        let period = Duration::from_secs(settings.ping_interval.get());
        Self {
            tick: interval_at(Instant::now() + period, period),
            pong_timeout: Duration::from_secs(settings.ping_timeout.get()),
            deadline: None,
        }
    }

    fn pong(&mut self) {
        self.deadline = None;
    }

    fn ping(&mut self, broker: &BroadcastBroker, registration: &Registration) {
        if self.deadline.is_none() {
            broker.ping(registration);
            self.deadline = Some(Instant::now() + self.pong_timeout);
        }
    }
}

async fn pong_due(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

/// The bridge's first private frame. Only `bridge_ready` at version 1 is read.
#[derive(Deserialize)]
struct Ready {
    #[serde(rename = "type")]
    kind: String,
    version: u64,
    generation: String,
    admitted: bool,
    #[serde(default)]
    confined: bool,
    status: Option<u16>,
    body: Option<String>,
    close_code: Option<u16>,
    reason: Option<String>,
}

/// One admitted public connection, held by its binding until it ends.
struct Leg {
    registration: Registration,
    stop: oneshot::Sender<CloseFrame>,
}

/// The supervisor token that proved a bind, with its generation and bounds.
struct Binding {
    generation: String,
    settings: Settings,
    token: String,
    legs: HashMap<ConnectionId, Leg>,
    sets: Arc<Mutex<restamp::Sets>>,
}

#[derive(Default)]
struct State {
    binding: Option<Binding>,
    shutting_down: bool,
}

/// The binding a public upgrade was admitted under.
#[derive(Clone)]
struct Captured {
    generation: String,
    settings: Settings,
}

/// A public upgrade the bridge admitted.
struct Admitted {
    entry: EntryMode,
    id: ConnectionId,
    captured: Captured,
    confined: bool,
    native: Native,
    lifetime: Option<Lifetime>,
}

/// The selected Native claims the upgrade carried, if any, and the caller agreed for
/// them. Without an agreed caller every registered claim is refused.
struct Native {
    registry: Option<Arc<WsRegistry>>,
    caller: Option<Caller>,
}

/// An admitted bridge, counted until shutdown may stop waiting for it.
enum Socket {
    /// An agreed caller with Native claims: its connection runs the lifecycle hooks.
    Verified(Arc<WsRegistry>, Box<Connection>),
    /// No agreed caller: counted for its closes alone, with no hook.
    Raw(Enrollment),
}

/// One registered connection's two sides and the signals that end it.
struct Relay {
    registration: Registration,
    public: SplitStream<Public>,
    leg_tx: SplitSink<Bridge, Message>,
    leg_rx: SplitStream<Bridge>,
    settings: Settings,
    stop: oneshot::Receiver<CloseFrame>,
    done: Fuse<oneshot::Receiver<()>>,
}

/// Why a private bind or publish was refused. Nothing was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    Proof,
    Stale,
    Unavailable,
}

impl Refusal {
    pub(super) fn status(self) -> StatusCode {
        match self {
            Self::Proof => StatusCode::FORBIDDEN,
            Self::Stale => StatusCode::CONFLICT,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// One validated publish or subscribe operation, ready to apply.
pub(super) enum Op {
    Publish {
        filter: Value,
        batch: Batch,
    },
    /// A Python terminal event that takes the native lease's stamp.
    Stamp(restamp::Rebuilt),
    Lost(restamp::Lost),
    Subscribe {
        leg: ConnectionId,
        events: Vec<String>,
    },
}

struct Inner {
    broker: BroadcastBroker,
    secret: String,
    token: Option<TokenSlot>,
    backend: SocketAddr,
    gates: Mutex<HashMap<Site, Gate>>,
    state: Mutex<State>,
    next_connection: AtomicU64,
    connections: Arc<ConnectionRuntime>,
    /// Tells every open socket to prove its credential now.
    credential_changes: watch::Sender<()>,
}

#[derive(Clone, Copy)]
enum SocketMode {
    Bridged,
    LegFree(Option<Settings>),
}

const DEFAULT_MODE: SocketMode = SocketMode::Bridged;

/// The native transport shared by both public entries and the private
/// endpoints.
#[derive(Clone)]
pub struct NativeWs {
    mode: SocketMode,
    inner: Arc<Inner>,
    admission: Option<AdmissionHandle>,
    lifetime_timing: ChannelTiming,
    /// Set while this daemon serves the terminal family beside Python's host.
    terminal: Option<Arc<TerminalHandle>>,
}

impl NativeWs {
    pub fn new(
        broker: BroadcastBroker,
        secret: String,
        token: Option<TokenSlot>,
        backend: SocketAddr,
    ) -> Self {
        Self {
            mode: DEFAULT_MODE,
            admission: None,
            lifetime_timing: ChannelTiming::default(),
            terminal: None,
            inner: Arc::new(Inner {
                broker,
                secret,
                token,
                backend,
                gates: Mutex::default(),
                state: Mutex::default(),
                next_connection: AtomicU64::new(1),
                connections: Arc::default(),
                credential_changes: watch::Sender::default(),
            }),
        }
    }

    /// Select the worker-independent transport, with absent settings disabling upgrades.
    pub fn with_leg_free(mut self, settings: Option<Settings>) -> Self {
        self.mode = SocketMode::LegFree(settings);
        self
    }

    /// Replace the default lifetime timing, which the node channel shares.
    pub fn with_lifetime_timing(mut self, timing: ChannelTiming) -> Self {
        self.lifetime_timing = timing;
        self
    }

    /// Makes every open socket prove its credential now, after one may have ended.
    pub(crate) fn recheck_credentials(&self) {
        self.inner.credential_changes.send_replace(());
    }

    pub(super) fn lifetime(&self, credential: Option<Credential>) -> Option<Lifetime> {
        let changed = self.inner.credential_changes.subscribe();
        credential.map(|credential| Lifetime::new(credential, self.lifetime_timing, changed))
    }

    pub(crate) fn with_admission(mut self, admission: Option<AdmissionHandle>) -> Self {
        self.admission = admission;
        self
    }

    /// Admits one public upgrade on `entry` that came through no front door, so nothing
    /// names the credential it would live by. The daemon's own entry is `accept_from`.
    pub async fn accept(
        &self,
        request: Request<Body>,
        entry: EntryMode,
        peer: SocketAddr,
    ) -> Response<Body> {
        self.admit(request, entry, peer, BackendState::Down, Ok(None))
            .await
    }

    pub(super) async fn admit(
        &self,
        request: Request<Body>,
        entry: EntryMode,
        peer: SocketAddr,
        backend_state: BackendState,
        credential: Result<Option<Credential>, Refused>,
    ) -> Response<Body> {
        if let SocketMode::LegFree(settings) = self.mode {
            return self.accept_leg_free(request, entry, settings, credential);
        }
        let (fence, refusal) = match worker_admission::admit(
            self.admission.as_ref(),
            request.method(),
            request.uri().path(),
            request.headers(),
        ) {
            Ok(fence) => (fence, None),
            Err(snapshot) => (None, Some(snapshot)),
        };
        if let Some(snapshot) = refusal
            && entry == EntryMode::Direct
        {
            return unavailable_with_admission(
                self.inner.backend,
                backend_state,
                None,
                Some(snapshot),
            );
        }
        let mut request = request;
        let response = match handshake(&request) {
            Ok(response) => response,
            Err(refusal) => return *refusal,
        };
        let upgrade = hyper::upgrade::on(&mut request);
        if refusal.is_some() || self.lease_gap() {
            return self.unavailable_for(entry, response, upgrade);
        }
        let Some(captured) = self.captured() else {
            return self.unavailable_for(entry, response, upgrade);
        };
        let credential = match credential {
            Ok(credential) => credential,
            Err(refused) => return refuse(refused, response, upgrade),
        };
        let id = self.next_connection_id();
        // Built before the first await: the public request body is not Sync, so
        // no borrow of it may live across a suspension point.
        let Some(leg_request) = self.leg_request(&request, entry, peer, &captured, id) else {
            return self.unavailable_for(entry, response, upgrade);
        };
        let registry = request.extensions().get::<Arc<WsRegistry>>().cloned();
        let caller = dispatch::verified_caller(entry, &request);
        let opened = timeout(
            READY_TIMEOUT,
            self.open_leg(leg_request, &captured, fence.as_ref()),
        )
        .await;
        let Ok(Some((leg, ready))) = opened else {
            return self.unavailable_for(entry, response, upgrade);
        };
        if ready.admitted {
            // Either principal's confinement holds the broker, so a disagreement between
            // the front door and Python narrows the socket's authority and never widens it.
            let confined = ready.confined || matches!(caller, Some(Caller::BrowserConfined(_)));
            let admitted = Admitted {
                entry,
                id,
                captured,
                confined,
                native: Native {
                    registry,
                    caller: dispatch::agreed(caller, ready.confined),
                },
                lifetime: self.lifetime(credential),
            };
            tokio::spawn(self.clone().attach(upgrade, leg, admitted));
            return response;
        }
        match entry {
            EntryMode::Direct => {
                match ready
                    .status
                    .and_then(|status| StatusCode::from_u16(status).ok())
                {
                    Some(status) if status.is_client_error() || status.is_server_error() => {
                        let mut refusal = Response::new(Body::from(ready.body.unwrap_or_default()));
                        *refusal.status_mut() = status;
                        refusal
                    }
                    _ => self.unavailable_for(entry, response, upgrade),
                }
            }
            EntryMode::Browser => match (ready.close_code, ready.reason) {
                (Some(code), Some(reason)) => {
                    close_after_upgrade(
                        upgrade,
                        CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.into(),
                        },
                    );
                    response
                }
                _ => self.unavailable_for(entry, response, upgrade),
            },
        }
    }

    /// Retires the binding whose proving token stops authorizing. Each status
    /// change is re-evaluated under the binding lock, so a delayed change never
    /// retires a replacement that proved its own token. The connections close with
    /// 1012, or with 1001 once shutdown has begun.
    pub async fn retire_on_backend_change(&self, mut status: watch::Receiver<BackendStatus>) {
        while status.changed().await.is_ok() {
            {
                let mut state = self.lock_state();
                let (code, reason) = if state.shutting_down {
                    (CloseCode::Away, SHUTDOWN)
                } else {
                    (CloseCode::Restart, RESTART)
                };
                if let Some(binding) = state
                    .binding
                    .take_if(|binding| !self.authorizes(&binding.token))
                {
                    self.retire(binding.legs, code, reason);
                }
            }
            self.pass(Site::BackendChecked).await;
        }
    }

    /// Stops admission. The open connections stay until [`Self::shutdown`], which the runtime
    /// owner calls once the families have deactivated.
    pub fn begin_shutdown(&self) {
        self.lock_state().shutting_down = true;
        self.inner.connections.begin_shutdown();
    }

    /// Stops admission, closes every public connection with 1001, and waits for each socket's
    /// closes and disconnect hooks and then the durable work. The next call finishes one that
    /// was cut, but a cut during the durable drain aborts the work left.
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.inner
            .connections
            .shutdown(async {
                let mut state = self.lock_state();
                if let Some(binding) = state.binding.take() {
                    self.retire(binding.legs, CloseCode::Away, SHUTDOWN);
                }
            })
            .await;
    }

    /// Parks the next request that reaches `site` until the returned hold is
    /// released.
    #[doc(hidden)]
    pub fn hold_next(&self, site: Site) -> Held {
        let (arrived_tx, arrived) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        self.inner
            .gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                site,
                Gate {
                    arrived: arrived_tx,
                    release: release_rx,
                },
            );
        Held { arrived, release }
    }

    /// Proof for a private request: a loopback peer, the pair secret, and a
    /// token that passes now. Returns the proven token.
    pub(super) fn prove(&self, headers: &HeaderMap, peer: SocketAddr) -> Option<String> {
        if !is_loopback(peer.ip()) {
            return None;
        }
        let secret = headers.get("x-gobby-front-door")?.as_bytes();
        if !same_bytes(secret, self.inner.secret.as_bytes()) {
            return None;
        }
        let token = headers.get("x-gobby-backend-token")?.to_str().ok()?;
        self.authorizes(token).then(|| token.to_owned())
    }

    /// Installs a binding for `token`, retiring the previous generation's
    /// connections with 1012. Nothing changes unless the token still passes.
    pub(super) fn commit_bind(
        &self,
        token: &str,
        settings: Settings,
        generation: String,
    ) -> Result<(), Refusal> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(Refusal::Unavailable);
        }
        if !self.authorizes(token) {
            return Err(Refusal::Proof);
        }
        let previous = state.binding.replace(Binding {
            generation,
            settings,
            token: token.to_owned(),
            legs: HashMap::new(),
            sets: Arc::default(),
        });
        if let Some(previous) = previous {
            self.retire(previous.legs, CloseCode::Restart, RESTART);
        }
        Ok(())
    }

    /// Applies operations in order once the token passes and the generation is
    /// current. A subscription for a connection outside the binding is skipped.
    pub(super) fn commit_publish(
        &self,
        token: &str,
        generation: &str,
        ops: Vec<Op>,
    ) -> Result<(), Refusal> {
        let state = self.lock_state();
        if !self.authorizes(token) {
            return Err(Refusal::Proof);
        }
        let Some(binding) = state
            .binding
            .as_ref()
            .filter(|binding| binding.generation == generation)
        else {
            return Err(Refusal::Stale);
        };
        for op in ops {
            match op {
                Op::Publish { filter, batch } => self.inner.broker.publish(&filter, &batch),
                Op::Stamp(rebuilt) => self.stamp(rebuilt),
                Op::Lost(lost) => self.resync(&lost),
                Op::Subscribe { leg, events } => {
                    if let Some(leg) = binding.legs.get(&leg) {
                        self.inner
                            .broker
                            .add_bound_subscriptions(&leg.registration, events);
                    }
                }
            }
        }
        Ok(())
    }

    /// The public frame bound of `generation`, when it is still current.
    pub(super) fn frame_limit(&self, generation: &str) -> Option<usize> {
        let state = self.lock_state();
        state
            .binding
            .as_ref()
            .filter(|binding| binding.generation == generation)
            .map(|binding| binding.settings.max_message_size.get())
    }

    /// Parks this request at `site` when a test holds it, then lets it
    /// continue. Never called under the binding lock.
    pub(super) async fn pass(&self, site: Site) {
        let gate = self
            .inner
            .gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&site);
        if let Some(gate) = gate {
            let _ = gate.arrived.send(());
            let _ = gate.release.await;
        }
    }

    fn next_connection_id(&self) -> ConnectionId {
        ConnectionId::new(self.inner.next_connection.fetch_add(1, Ordering::Relaxed))
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `token` passes the supervisor's current-incarnation check.
    fn authorizes(&self, token: &str) -> bool {
        self.inner
            .token
            .as_ref()
            .is_some_and(|slot| slot.authorize(Some(token)).is_ok())
    }

    fn captured(&self) -> Option<Captured> {
        let state = self.lock_state();
        let open = state.binding.as_ref().filter(|_| !state.shutting_down);
        open.map(|binding| Captured {
            generation: binding.generation.clone(),
            settings: binding.settings,
        })
    }

    fn unavailable_for(
        &self,
        entry: EntryMode,
        response: Response<Body>,
        upgrade: OnUpgrade,
    ) -> Response<Body> {
        match entry {
            EntryMode::Direct => unavailable(self.inner.backend, BackendState::Down),
            EntryMode::Browser => {
                close_after_upgrade(upgrade, close_frame(CloseCode::Again, UNAVAILABLE));
                response
            }
        }
    }

    /// Closes each connection in `legs` with `code`: the public side retires
    /// at once, and the private side is told to close.
    fn retire(&self, legs: HashMap<ConnectionId, Leg>, code: CloseCode, reason: &'static str) {
        for leg in legs.into_values() {
            self.inner
                .broker
                .retire_with(&leg.registration, code, reason);
            let _ = leg.stop.send(close_frame(code, reason));
        }
    }

    /// The private request for one leg: the bridge path, the synthesized
    /// headers, and the allowlisted public headers. Synchronous, so no borrow
    /// of the public request lives across an await.
    fn leg_request(
        &self,
        request: &Request<Body>,
        entry: EntryMode,
        peer: SocketAddr,
        captured: &Captured,
        id: ConnectionId,
    ) -> Option<Request<()>> {
        let mut leg_request = format!("ws://{}{}", self.inner.backend, BRIDGE_PATH)
            .into_client_request()
            .ok()?;
        let leg_headers = leg_request.headers_mut();
        leg_headers.insert(
            "x-gobby-front-door",
            HeaderValue::from_str(&self.inner.secret).ok()?,
        );
        leg_headers.insert(
            "x-gobby-ws-generation",
            HeaderValue::from_str(&captured.generation).ok()?,
        );
        leg_headers.insert(
            "x-gobby-ws-entry",
            HeaderValue::from_static(match entry {
                EntryMode::Direct => "direct",
                EntryMode::Browser => "browser",
            }),
        );
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |path| path.as_str());
        leg_headers.insert("x-gobby-ws-path", HeaderValue::from_str(path).ok()?);
        leg_headers.insert(
            "x-gobby-ws-leg",
            HeaderValue::from_str(&id.get().to_string()).ok()?,
        );
        leg_headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(&canonical(peer.ip()).to_string()).ok()?,
        );
        let proto = if request
            .headers()
            .get("x-forwarded-proto")
            .is_some_and(|value| value.as_bytes() == b"https")
        {
            "https"
        } else {
            "http"
        };
        leg_headers.insert("x-forwarded-proto", HeaderValue::from_static(proto));
        for name in FORWARDED {
            if let Some(value) = request.headers().get(name) {
                leg_headers.insert(name, value.clone());
            }
        }
        // The front door reads every Cookie header in order (`session_cookie`), and the
        // bridge keeps only the first, so the leg gets them all joined into one.
        let cookies: Vec<&[u8]> = request
            .headers()
            .get_all(COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        if !cookies.is_empty() {
            leg_headers.insert(
                COOKIE,
                HeaderValue::from_bytes(&cookies.join(&b"; "[..])).ok()?,
            );
        }

        Some(leg_request)
    }

    /// Opens the private leg and reads its first frame. `None` fails closed:
    /// a missing or late first frame, or one that is not `bridge_ready` for
    /// version 1 and the captured generation. A leg connected after its admitted worker
    /// generation ended fails closed too.
    async fn open_leg(
        &self,
        leg_request: Request<()>,
        captured: &Captured,
        fence: Option<&LegFence>,
    ) -> Option<(Bridge, Ready)> {
        let stream = worker_admission::connect_leg(self.inner.backend, fence)
            .await
            .ok()?;
        let (mut leg, _) =
            tokio_tungstenite::client_async_with_config(leg_request, stream, Some(leg_config()))
                .await
                .ok()?;
        let Some(Ok(Message::Text(text))) = leg.next().await else {
            return None;
        };
        let ready: Ready = serde_json::from_str(text.as_str()).ok()?;
        let valid = ready.kind == "bridge_ready"
            && ready.version == 1
            && ready.generation == captured.generation;
        valid.then_some((leg, ready))
    }

    /// Completes the public upgrade, registers the connection if its generation
    /// is still current, and relays frames until one side ends.
    async fn attach(self, upgrade: OnUpgrade, leg: Bridge, admitted: Admitted) {
        let Admitted {
            entry,
            id,
            captured,
            confined,
            native,
            lifetime,
        } = admitted;
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let public = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(public_config(captured.settings)),
        )
        .await;
        self.pass(Site::Register).await;
        let (sink, stream): (SplitSink<Public, Message>, SplitStream<Public>) = public.split();
        let (done_tx, done) = oneshot::channel();
        let (stop_tx, stop) = oneshot::channel();
        let Native { registry, caller } = native;
        let (registration, socket) = {
            let mut state = self.lock_state();
            let closing = state.shutting_down;
            let open = !closing && !self.lease_gap();
            match state
                .binding
                .as_mut()
                .filter(|binding| open && binding.generation == captured.generation)
            {
                Some(binding) => {
                    let Ok(registration) =
                        self.inner
                            .broker
                            .register_greeting(id, entry, confined, sink, move || {
                                let _ = done_tx.send(());
                            })
                    else {
                        return;
                    };
                    binding.legs.insert(
                        id,
                        Leg {
                            registration: registration.clone(),
                            stop: stop_tx,
                        },
                    );
                    let socket = match (&registry, caller) {
                        (Some(registry), Some(caller)) => Connection::new(
                            Arc::clone(&self.inner.connections),
                            self.inner.broker.clone(),
                            registration.clone(),
                            caller,
                            registry.lifecycle().to_vec(),
                            captured.settings.max_message_size.get(),
                        )
                        .map(|connection| {
                            Socket::Verified(Arc::clone(registry), Box::new(connection))
                        }),
                        _ => self.inner.connections.enroll().map(Socket::Raw),
                    };
                    // Shutdown flips the runtime only after `shutting_down`, which this lock
                    // has ruled out, so a refusal here is a broken invariant: fail closed.
                    let Some(socket) = socket else {
                        binding.legs.remove(&id);
                        self.inner.broker.disconnect(&registration);
                        return;
                    };
                    (registration, socket)
                }
                None => {
                    let frame = if closing {
                        close_frame(CloseCode::Away, SHUTDOWN)
                    } else {
                        close_frame(CloseCode::Restart, RESTART)
                    };
                    tokio::spawn(close_unregistered(sink, leg, frame));
                    return;
                }
            }
        };
        let (leg_tx, leg_rx): (SplitSink<Bridge, Message>, SplitStream<Bridge>) = leg.split();
        let mut relay = Relay {
            registration,
            public: stream,
            leg_tx,
            leg_rx,
            settings: captured.settings,
            stop,
            done: done.fuse(),
        };
        match socket {
            Socket::Verified(registry, connection) => {
                let connection = connection.with_lifetime(lifetime);
                self.clone()
                    .serve_verified(relay, registry, connection)
                    .await;
            }
            Socket::Raw(enrollment) => {
                let served = self.serve_raw(&mut relay, registry);
                if let Some(end) = Lifetime::guard(lifetime, served).await {
                    let (code, reason) = end.close();
                    self.inner
                        .broker
                        .retire_with(&relay.registration, code, reason);
                    close_leg(&mut relay.leg_tx, end.frame()).await;
                }
                // The private close went out in the relay; the public one settles here, and
                // only then does shutdown stop waiting for this socket.
                if !relay.done.is_terminated() {
                    let _ = (&mut relay.done).await;
                }
                drop(enrollment);
            }
        }
        self.release(&captured.generation, id);
    }

    /// Drops the leg from the binding, unless the binding was replaced first.
    fn release(&self, generation: &str, id: ConnectionId) {
        let mut state = self.lock_state();
        if let Some(binding) = state
            .binding
            .as_mut()
            .filter(|binding| binding.generation == generation)
        {
            binding.legs.remove(&id);
        }
    }
}

fn public_config(settings: Settings) -> WebSocketConfig {
    let bound = settings.max_message_size.get();
    WebSocketConfig::default()
        .max_message_size(Some(bound))
        .max_frame_size(Some(bound))
}

fn leg_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_QUEUED_BYTES))
        .max_frame_size(Some(MAX_QUEUED_BYTES))
}
