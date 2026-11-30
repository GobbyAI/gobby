//! The gateway's `/mcp` session table: which Python sessions the gateway may serve
//! natively, for whom, and whether they are still live.
//!
//! An entry is created only when a relayed `initialize` from an API key or a class A cookie
//! is answered with the JSON-RPC result that correlates with it. It carries the owner key
//! of the credential that opened it and a snapshot of the backend status watch taken
//! before the `initialize` was forwarded. It is dropped on a confirmed DELETE, a relayed
//! 404 for a request sent under that same entry, any backend status publish since its
//! snapshot, and idle expiry.
//!
//! Before any native effect the gateway probes the session with a JSON-RPC `ping` to
//! Python on the current request's credentials. Only the correlated `ping` result yields a
//! [`Ticket`], and [`SessionTable::check`] and [`SessionTable::commit`] fence each effect
//! on that ticket in one step each. Neither holds the table's lock across an await.
//!
//! The snapshot reads the watch channel's shared version, which every send moves. So any
//! publish after the snapshot, coalesced ones included, fails the fence whether or not the
//! cleanup task has run; the cleanup task only frees dead entries.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, Response, StatusCode};
use gobby_core::admission::{Admission, Caller, InternalCall, OutboundRequest};
use gobby_core::family::BackendStatus;
use gobby_core::route_family::BoxFut;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::front_door::admission::cookie::token_hash;
use crate::front_door::internal_call::VerifiedCredential;

/// How much of a relayed `initialize` answer the tee reads for its result.
pub const HANDSHAKE_LIMIT: usize = 64 * 1024;

/// How much of a `ping` answer the probe reads for its result.
pub const PROBE_LIMIT: usize = 16 * 1024;

/// How long the probe waits for the `ping` result.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// How long an entry with no request in flight and no open stream stays after its last
/// request ended.
pub const IDLE_EXPIRY: Duration = Duration::from_secs(1800);

/// The prefix of every probe's JSON-RPC id.
pub const PROBE_ID_PREFIX: &str = "gw-probe-";

/// The MCP session header.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// The MCP protocol version header, carried from the current request onto its probe.
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// How often the cleanup task looks for idle entries between backend publishes.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// The SDK's body for a session that does not exist, in its key order.
const SESSION_NOT_FOUND: &str =
    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Session not found"}}"#;

/// Who opened a session: the credential, not only the user.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OwnerKey {
    /// A resolved API key.
    ApiKey {
        user_id: String,
        machine_id: String,
        key_id: String,
    },
    /// A class A browser session.
    Browser {
        user_id: String,
        /// The hash of the cookie token, which keys the browser session's row.
        cookie_session: String,
    },
}

impl OwnerKey {
    /// The owner key of an admitted request, read from the admission and the verified
    /// credential on its extensions: only an API key or a class A cookie has one.
    pub fn of(extensions: &Extensions) -> Option<Self> {
        let caller = match extensions.get::<Admission>()? {
            Admission::Admitted(caller) => caller,
            Admission::Unauthenticated | Admission::Rejected(_) => return None,
        };
        match (caller, extensions.get::<VerifiedCredential>()?) {
            (
                Caller::ApiKey {
                    user_id,
                    machine_id,
                    key_id,
                },
                VerifiedCredential::ApiKey(_),
            ) => Some(Self::ApiKey {
                user_id: user_id.clone(),
                machine_id: machine_id.clone(),
                key_id: key_id.clone(),
            }),
            (Caller::Browser { user_id }, VerifiedCredential::BrowserCookie(token)) => {
                Some(Self::Browser {
                    user_id: user_id.clone(),
                    cookie_session: token_hash(token),
                })
            }
            _ => None,
        }
    }
}

/// A test hook awaited after the probe and before the commit of a native effect.
pub trait EffectBarrier: Send + Sync {
    /// Runs in the gap between the probe that issued `ticket` and its commit.
    fn between<'a>(&'a self, ticket: &'a Ticket) -> BoxFut<'a, ()>;
}

/// Whether the watch was published since `receiver` last saw it. A closed channel counts
/// as changed.
fn published(receiver: &watch::Receiver<BackendStatus>) -> bool {
    receiver.has_changed().unwrap_or(true)
}

/// The backend status watch as seen before a relayed `initialize` was forwarded.
#[derive(Clone, Debug)]
pub struct Snapshot {
    backend: watch::Receiver<BackendStatus>,
}

impl Snapshot {
    /// Whether the backend status was published since the snapshot was taken. A closed
    /// channel counts as changed.
    pub fn has_changed(&self) -> bool {
        published(&self.backend)
    }
}

/// An entry's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryState {
    /// Servable.
    Open,
    /// A tracked DELETE is in flight under `token`; only that DELETE's rejection or
    /// ambiguous answer reopens the entry.
    Closing { token: DeleteToken },
}

/// A read of one entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryView {
    pub incarnation: u64,
    pub owner: OwnerKey,
    pub state: EntryState,
    pub state_version: u64,
    pub in_flight: usize,
    pub open_streams: usize,
}

/// What a passing probe issued: the entry it found and the backend watch as the probe saw
/// it.
#[derive(Clone, Debug)]
pub struct Ticket {
    session_id: String,
    incarnation: u64,
    state_version: u64,
    backend: watch::Receiver<BackendStatus>,
}

impl Ticket {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    pub fn state_version(&self) -> u64 {
        self.state_version
    }

    /// Whether the backend status was published since the probe.
    pub fn backend_changed(&self) -> bool {
        published(&self.backend)
    }
}

/// The entry a ticket names is gone, closing, moved on, or its backend changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

/// What a guard counts on its entry.
#[derive(Clone, Copy, Debug)]
enum Count {
    InFlight,
    Stream,
}

/// One count held on one entry incarnation until dropped; its drop is the entry's last
/// request time.
struct Held {
    shared: Arc<Mutex<Inner>>,
    session_id: String,
    incarnation: u64,
    count: Count,
}

impl fmt::Debug for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Held")
            .field("session_id", &self.session_id)
            .field("incarnation", &self.incarnation)
            .field("count", &self.count)
            .finish()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut inner = lock(&self.shared);
        let Some(entry) = inner.current(&self.session_id, self.incarnation) else {
            return;
        };
        match self.count {
            Count::InFlight => entry.in_flight = entry.in_flight.saturating_sub(1),
            Count::Stream => entry.open_streams = entry.open_streams.saturating_sub(1),
        }
        entry.last_request = Instant::now();
    }
}

/// Holds one native effect in its entry's in-flight count until dropped.
#[derive(Debug)]
pub struct EffectGuard {
    _held: Held,
}

/// Holds one relayed request in its entry's in-flight count until dropped; its drop is
/// the entry's last request time.
#[derive(Debug)]
pub struct RequestGuard {
    held: Held,
}

impl RequestGuard {
    /// The incarnation of the entry the request was counted on.
    pub fn incarnation(&self) -> u64 {
        self.held.incarnation
    }
}

/// Holds one open relayed GET stream on its entry until dropped.
#[derive(Debug)]
pub struct StreamGuard {
    held: Held,
}

impl StreamGuard {
    /// The incarnation of the entry the stream was counted on.
    pub fn incarnation(&self) -> u64 {
        self.held.incarnation
    }
}

/// A tracked DELETE: the entry it closed and the token it closed it with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteToken {
    incarnation: u64,
    token: u64,
}

/// How a relayed DELETE ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteAnswer {
    /// Python answered with this status.
    Status(StatusCode),
    /// No answer: a transport error, a timeout or a client disconnect.
    Failed,
}

/// What a DELETE's answer means for its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settlement {
    /// The session is terminated.
    Confirmed,
    /// Python refused the DELETE before touching the session.
    Rejected,
    /// The session may or may not be terminated.
    Ambiguous,
}

impl DeleteAnswer {
    /// The settlement this answer gives: 200 or 404 terminated the session, every other
    /// 4xx was refused before the SDK touched it, and anything else is unknown.
    pub fn settlement(&self) -> Settlement {
        match self {
            Self::Status(StatusCode::OK | StatusCode::NOT_FOUND) => Settlement::Confirmed,
            Self::Status(status) if status.is_client_error() => Settlement::Rejected,
            Self::Status(_) | Self::Failed => Settlement::Ambiguous,
        }
    }
}

/// What a probe decided.
#[derive(Debug)]
pub enum ProbeOutcome {
    /// The correlated `ping` result came back: the call may proceed on this ticket.
    Proceed(Ticket),
    /// Python answered 404: the entry is dropped and the request relays.
    Gone,
    /// Anything else: the request relays.
    Relay,
}

/// A relayed `initialize` the tee watches for its result.
#[derive(Debug)]
pub struct PendingInitialize {
    /// The JSON-RPC id of the `initialize` request.
    pub request_id: Value,
    /// The owner key of the credential that sent it.
    pub owner: OwnerKey,
    /// The backend watch as seen before it was forwarded.
    pub snapshot: Snapshot,
}

/// One held session.
struct Entry {
    incarnation: u64,
    owner: OwnerKey,
    snapshot: watch::Receiver<BackendStatus>,
    state: EntryState,
    state_version: u64,
    last_request: Instant,
    in_flight: usize,
    open_streams: usize,
}

impl Entry {
    /// Open, and no backend publish since its snapshot.
    fn servable(&self) -> bool {
        self.state == EntryState::Open && !published(&self.snapshot)
    }

    /// No backend publish since its snapshot, and not idle past [`IDLE_EXPIRY`].
    fn alive(&self, now: Instant) -> bool {
        if published(&self.snapshot) {
            return false;
        }
        self.in_flight > 0
            || self.open_streams > 0
            || now.saturating_duration_since(self.last_request) < IDLE_EXPIRY
    }

    fn view(&self) -> EntryView {
        EntryView {
            incarnation: self.incarnation,
            owner: self.owner.clone(),
            state: self.state,
            state_version: self.state_version,
            in_flight: self.in_flight,
            open_streams: self.open_streams,
        }
    }
}

/// The table's state, behind one mutex.
#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    incarnations: u64,
    tokens: u64,
}

impl Inner {
    /// The entry for `session_id` when it is still `incarnation`.
    fn current(&mut self, session_id: &str, incarnation: u64) -> Option<&mut Entry> {
        self.entries
            .get_mut(session_id)
            .filter(|entry| entry.incarnation == incarnation)
    }

    /// The entry `ticket` names, when every fence condition holds.
    fn fenced(&mut self, ticket: &Ticket) -> Result<&mut Entry, Stale> {
        let entry = self
            .current(&ticket.session_id, ticket.incarnation)
            .ok_or(Stale)?;
        let fresh = entry.state == EntryState::Open
            && entry.state_version == ticket.state_version
            && !published(&ticket.backend);
        if fresh { Ok(entry) } else { Err(Stale) }
    }
}

fn lock(shared: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The gateway's session table.
pub struct SessionTable {
    backend: watch::Receiver<BackendStatus>,
    internal: Arc<dyn InternalCall>,
    barrier: Option<Arc<dyn EffectBarrier>>,
    shared: Arc<Mutex<Inner>>,
    probes: AtomicU64,
}

impl SessionTable {
    /// A table over the backend status watch, probing through `internal`, with an optional
    /// barrier between probe and commit.
    pub fn new(
        backend: watch::Receiver<BackendStatus>,
        internal: Arc<dyn InternalCall>,
        barrier: Option<Arc<dyn EffectBarrier>>,
    ) -> Self {
        Self {
            backend,
            internal,
            barrier,
            shared: Arc::default(),
            probes: AtomicU64::new(0),
        }
    }

    /// The backend watch as seen now, taken immediately before a relayed `initialize` is
    /// forwarded.
    pub fn snapshot(&self) -> Snapshot {
        let mut backend = self.backend.clone();
        backend.borrow_and_update();
        Snapshot { backend }
    }

    /// Publishes an entry for `session_id` once its correlated `initialize` result was
    /// seen, unless the backend changed since `snapshot`. Returns the entry's incarnation.
    pub fn admit(&self, session_id: &str, owner: OwnerKey, snapshot: &Snapshot) -> Option<u64> {
        let mut inner = lock(&self.shared);
        if snapshot.has_changed() {
            return None;
        }
        inner.incarnations += 1;
        let incarnation = inner.incarnations;
        let entry = Entry {
            incarnation,
            owner,
            snapshot: snapshot.backend.clone(),
            state: EntryState::Open,
            state_version: 0,
            last_request: Instant::now(),
            in_flight: 0,
            open_streams: 0,
        };
        inner.entries.insert(session_id.to_owned(), entry);
        Some(incarnation)
    }

    /// The entry for `session_id`, if one is held.
    pub fn entry(&self, session_id: &str) -> Option<EntryView> {
        lock(&self.shared).entries.get(session_id).map(Entry::view)
    }

    /// How many entries are held.
    pub fn len(&self) -> usize {
        lock(&self.shared).entries.len()
    }

    /// Whether no entry is held.
    pub fn is_empty(&self) -> bool {
        lock(&self.shared).entries.is_empty()
    }

    /// Whether `session_id` names a live Open entry whose owner key is `owner`.
    pub fn serves(&self, session_id: &str, owner: &OwnerKey) -> bool {
        lock(&self.shared)
            .entries
            .get(session_id)
            .is_some_and(|entry| entry.servable() && entry.owner == *owner)
    }

    /// Sends one `ping` in `session_id` to Python on `inbound`'s credentials and judges its
    /// correlated result. A session with no live Open entry for the request's owner key is
    /// not probed.
    pub async fn probe(&self, inbound: &Parts, session_id: &str) -> ProbeOutcome {
        let Some(owner) = OwnerKey::of(&inbound.extensions) else {
            return ProbeOutcome::Relay;
        };
        let ticket = {
            let inner = lock(&self.shared);
            match inner.entries.get(session_id) {
                Some(entry) if entry.servable() && entry.owner == owner => Ticket {
                    session_id: session_id.to_owned(),
                    incarnation: entry.incarnation,
                    state_version: entry.state_version,
                    backend: entry.snapshot.clone(),
                },
                _ => return ProbeOutcome::Relay,
            }
        };
        let number = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
        let id = Value::String(format!("{PROBE_ID_PREFIX}{number}"));
        let Some(outbound) = ping(inbound, session_id, &id) else {
            return ProbeOutcome::Relay;
        };
        let answer = tokio::time::timeout(PROBE_DEADLINE, async {
            let response = self.internal.forward(inbound, outbound).await.ok()?;
            Some(judge_ping(response, &id).await)
        })
        .await;
        match answer {
            Ok(Some(PingAnswer::NotFound)) => {
                self.remove(session_id, ticket.incarnation);
                ProbeOutcome::Gone
            }
            Ok(Some(PingAnswer::Result)) if self.check(&ticket).is_ok() => {
                ProbeOutcome::Proceed(ticket)
            }
            _ => ProbeOutcome::Relay,
        }
    }

    /// The internal caller the table probes through, which every other gateway-originated
    /// request to Python's `/mcp` uses too.
    pub(crate) fn internal(&self) -> &Arc<dyn InternalCall> {
        &self.internal
    }

    /// The fence before the policy pass.
    pub fn check(&self, ticket: &Ticket) -> Result<(), Stale> {
        lock(&self.shared).fenced(ticket).map(drop)
    }

    /// The fence immediately before a native effect.
    pub fn commit(&self, ticket: &Ticket) -> Result<EffectGuard, Stale> {
        let mut inner = lock(&self.shared);
        let entry = inner.fenced(ticket)?;
        entry.in_flight += 1;
        Ok(EffectGuard {
            _held: self.held(
                ticket.session_id.clone(),
                ticket.incarnation,
                Count::InFlight,
            ),
        })
    }

    /// Awaits the barrier, if any, then commits `ticket`.
    pub async fn fence(&self, ticket: &Ticket) -> Result<EffectGuard, Stale> {
        if let Some(barrier) = &self.barrier {
            barrier.between(ticket).await;
        }
        self.commit(ticket)
    }

    /// Marks the entry Closing before a DELETE from its owner is forwarded. A DELETE from
    /// any other credential, or for a session with no entry, is not tracked.
    pub fn begin_delete(&self, session_id: &str, owner: &OwnerKey) -> Option<DeleteToken> {
        let mut inner = lock(&self.shared);
        let token = inner.tokens + 1;
        let entry = inner
            .entries
            .get_mut(session_id)
            .filter(|entry| entry.owner == *owner)?;
        let token = DeleteToken {
            incarnation: entry.incarnation,
            token,
        };
        entry.state = EntryState::Closing { token };
        entry.state_version += 1;
        inner.tokens = token.token;
        Some(token)
    }

    /// Settles a tracked DELETE on its answer. A confirmed termination removes the entry of
    /// the DELETE's incarnation whatever DELETE now holds it; a rejection or an unknown
    /// outcome reopens it only while this DELETE still holds it.
    pub fn settle_delete(&self, token: DeleteToken, answer: DeleteAnswer) {
        let mut inner = lock(&self.shared);
        let Some(session_id) = inner
            .entries
            .iter()
            .find(|(_, entry)| entry.incarnation == token.incarnation)
            .map(|(session_id, _)| session_id.clone())
        else {
            return;
        };
        match answer.settlement() {
            Settlement::Confirmed => {
                inner.entries.remove(&session_id);
            }
            Settlement::Rejected | Settlement::Ambiguous => {
                if let Some(entry) = inner.entries.get_mut(&session_id)
                    && entry.state == (EntryState::Closing { token })
                {
                    entry.state = EntryState::Open;
                    entry.state_version += 1;
                }
            }
        }
    }

    /// Drops the entry for `session_id` after a relayed 404 for it, only while the entry is
    /// still the `incarnation` the relayed request was sent under. A request sent with no
    /// entry drops nothing.
    pub fn relayed_not_found(&self, session_id: &str, incarnation: Option<u64>) {
        if let Some(incarnation) = incarnation {
            self.remove(session_id, incarnation);
        }
    }

    /// Counts a relayed request, or a native one with no effect to fence, on `session_id`'s
    /// entry until the guard drops.
    pub fn request(&self, session_id: &str) -> Option<RequestGuard> {
        let held = self.count(session_id, Count::InFlight)?;
        Some(RequestGuard { held })
    }

    /// Counts an open relayed GET stream on `session_id`'s entry until the guard drops.
    pub fn stream(&self, session_id: &str) -> Option<StreamGuard> {
        let held = self.count(session_id, Count::Stream)?;
        Some(StreamGuard { held })
    }

    /// Removes every entry whose backend changed and every idle one. Returns how many it
    /// removed.
    pub fn sweep(&self) -> usize {
        let now = Instant::now();
        let mut inner = lock(&self.shared);
        let before = inner.entries.len();
        inner.entries.retain(|_, entry| entry.alive(now));
        before - inner.entries.len()
    }

    /// The cleanup task: removes dead entries on every backend status publish, and idle
    /// ones every [`SWEEP_INTERVAL`]. The fence never depends on it having run.
    pub fn cleanup(self: Arc<Self>) -> BoxFut<'static, ()> {
        // Not marked seen: a publish before the task first runs still wakes it.
        let mut backend = self.backend.clone();
        Box::pin(async move {
            let mut ticks = tokio::time::interval(SWEEP_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                self.sweep();
                tokio::select! {
                    changed = backend.changed() => {
                        if changed.is_err() {
                            self.sweep();
                            return;
                        }
                    }
                    _ = ticks.tick() => {}
                }
            }
        })
    }

    /// Streams a relayed `initialize` answer to the client unchanged, publishing an entry
    /// when its correlated result is seen within [`HANDSHAKE_LIMIT`].
    ///
    /// The answer is read only as the client reads it, so a client that stops reading
    /// before the result creates nothing. Only a 200 that names its session can carry one.
    pub fn tee_initialize(
        self: &Arc<Self>,
        pending: PendingInitialize,
        response: Response<Body>,
    ) -> Response<Body> {
        if response.status() != StatusCode::OK {
            return response;
        }
        let Some(session_id) = header_text(response.headers(), SESSION_HEADER) else {
            return response;
        };
        let Some(mut reader) = Correlator::new(
            response.headers(),
            pending.request_id.clone(),
            HANDSHAKE_LIMIT,
        ) else {
            return response;
        };
        let table = Arc::clone(self);
        let mut pending = Some(pending);
        let (parts, body) = response.into_parts();
        let body = body.map_frame(move |frame| {
            if let Some(data) = frame.data_ref()
                && pending.is_some()
            {
                let message = reader.feed(data);
                if let Some(message) = message
                    && initialize_result(&message)
                    && let Some(pending) = pending.take()
                {
                    table.admit(&session_id, pending.owner, &pending.snapshot);
                }
                if reader.done {
                    pending = None;
                }
            }
            frame
        });
        Response::from_parts(parts, Body::new(body))
    }

    /// Drops `session_id`'s entry when it is still `incarnation`.
    fn remove(&self, session_id: &str, incarnation: u64) {
        let mut inner = lock(&self.shared);
        if inner.current(session_id, incarnation).is_some() {
            inner.entries.remove(session_id);
        }
    }

    /// Adds one `count` to `session_id`'s entry, held until the returned value drops.
    fn count(&self, session_id: &str, count: Count) -> Option<Held> {
        let mut inner = lock(&self.shared);
        let entry = inner.entries.get_mut(session_id)?;
        match count {
            Count::InFlight => entry.in_flight += 1,
            Count::Stream => entry.open_streams += 1,
        }
        let incarnation = entry.incarnation;
        Some(self.held(session_id.to_owned(), incarnation, count))
    }

    fn held(&self, session_id: String, incarnation: u64, count: Count) -> Held {
        Held {
            shared: Arc::clone(&self.shared),
            session_id,
            incarnation,
            count,
        }
    }
}

/// The MCP SDK's answer for a session that does not exist.
pub fn session_not_found() -> Response<Body> {
    let mut response = Response::new(Body::from(SESSION_NOT_FOUND));
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// The probe's `ping` in `session_id` with JSON-RPC id `id`.
fn ping(inbound: &Parts, session_id: &str, id: &Value) -> Option<OutboundRequest> {
    in_session(
        inbound,
        session_id,
        &json!({"jsonrpc": "2.0", "id": id, "method": "ping"}),
    )
}

/// A gateway-originated POST of `message` to Python's `/mcp` in `session_id`, carrying the
/// current request's protocol version when it has one. `None` when the session id is not
/// a header value.
pub(crate) fn in_session(
    inbound: &Parts,
    session_id: &str,
    message: &Value,
) -> Option<OutboundRequest> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(SESSION_HEADER, HeaderValue::from_str(session_id).ok()?);
    if let Some(version) = inbound.headers.get(PROTOCOL_HEADER) {
        headers.insert(PROTOCOL_HEADER, version.clone());
    }
    Some(OutboundRequest {
        method: Method::POST,
        path: "/mcp".to_owned(),
        query: None,
        headers,
        body: Body::from(message.to_string()),
    })
}

/// What Python answered to a `ping`.
enum PingAnswer {
    /// The correlated result.
    Result,
    /// 404: the session is gone.
    NotFound,
    /// Anything else.
    Other,
}

/// Reads a `ping` answer up to [`PROBE_LIMIT`] for the response correlated with `id`.
async fn judge_ping(response: Response<Body>, id: &Value) -> PingAnswer {
    match response.status() {
        StatusCode::NOT_FOUND => return PingAnswer::NotFound,
        StatusCode::OK => {}
        _ => return PingAnswer::Other,
    }
    match correlated(response, id, PROBE_LIMIT).await {
        Some(message) if success(&message).is_some() => PingAnswer::Result,
        _ => PingAnswer::Other,
    }
}

/// Reads `response`, JSON or server-sent events, up to `limit` bytes for the JSON-RPC
/// response (result or error) whose id is `id`. `None` when it is not framed as either,
/// ends, breaks or passes the limit first.
pub(crate) async fn correlated(
    response: Response<Body>,
    id: &Value,
    limit: usize,
) -> Option<Value> {
    let mut reader = Correlator::new(response.headers(), id.clone(), limit)?;
    let mut body = response.into_body();
    while !reader.done {
        let Some(Ok(frame)) = body.frame().await else {
            break;
        };
        let Some(data) = frame.data_ref() else {
            continue;
        };
        if let Some(message) = reader.feed(data) {
            return Some(message);
        }
    }
    None
}

/// The `result` member of a JSON-RPC success: a response carrying a result and no error
/// member. `None` for an error, for a malformed response carrying both, or for anything else.
pub(crate) fn success(message: &Value) -> Option<&Value> {
    message
        .get("result")
        .filter(|_| message.get("error").is_none())
}

/// Whether `message` is an `initialize` result: a success carrying a protocol version.
fn initialize_result(message: &Value) -> bool {
    success(message)
        .and_then(|result| result.get("protocolVersion"))
        .is_some_and(Value::is_string)
}

/// How an answer frames its JSON-RPC messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    /// One JSON document.
    Json,
    /// Server-sent events, one message per event's `data`.
    Sse,
}

/// Reads an answer's first `limit` bytes for the JSON-RPC response whose id is `id`.
struct Correlator {
    framing: Framing,
    id: Value,
    limit: usize,
    seen: usize,
    buffer: Vec<u8>,
    /// The `data` lines of the server-sent event being read.
    data: Option<String>,
    /// Set once the response was found or can no longer be.
    done: bool,
}

impl Correlator {
    /// A reader for an answer with `headers`, or `None` when it is neither JSON nor
    /// server-sent events.
    fn new(headers: &HeaderMap, id: Value, limit: usize) -> Option<Self> {
        let content_type = header_text(headers, CONTENT_TYPE.as_str())?.to_ascii_lowercase();
        let framing = if content_type.starts_with("text/event-stream") {
            Framing::Sse
        } else if content_type.starts_with("application/json") {
            Framing::Json
        } else {
            return None;
        };
        Some(Self {
            framing,
            id,
            limit,
            seen: 0,
            buffer: Vec::new(),
            data: None,
            done: false,
        })
    }

    /// Feeds the next bytes. Returns the correlated response the first time it is seen
    /// within the limit; bytes past the limit are never read.
    fn feed(&mut self, bytes: &[u8]) -> Option<Value> {
        if self.done {
            return None;
        }
        let room = self.limit - self.seen;
        let taken = &bytes[..bytes.len().min(room)];
        self.seen += taken.len();
        self.buffer.extend_from_slice(taken);
        let found = match self.framing {
            Framing::Json => self.json(),
            Framing::Sse => self.events(),
        };
        if found.is_some() || taken.len() < bytes.len() {
            self.done = true;
        }
        found
    }

    /// The whole document, once it parses: the response when it correlates.
    fn json(&mut self) -> Option<Value> {
        let message = serde_json::from_slice::<Value>(&self.buffer).ok()?;
        self.done = true;
        self.correlated(message)
    }

    /// Every event completed so far: the first response that correlates.
    fn events(&mut self) -> Option<Value> {
        while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            let line = line.strip_suffix(b"\n").unwrap_or(&line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                let message = self
                    .data
                    .take()
                    .and_then(|data| serde_json::from_str(&data).ok());
                if let Some(found) = message.and_then(|message| self.correlated(message)) {
                    return Some(found);
                }
                continue;
            }
            let Some(value) = line.strip_prefix(b"data:") else {
                continue;
            };
            let value = value.strip_prefix(b" ").unwrap_or(value);
            let value = String::from_utf8_lossy(value);
            match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(&value);
                }
                None => self.data = Some(value.into_owned()),
            }
        }
        None
    }

    /// `message` when it is the response, result or error, whose id is this reader's.
    fn correlated(&self, message: Value) -> Option<Value> {
        let response = message.get("result").is_some() || message.get("error").is_some();
        (response && message.get("id") == Some(&self.id)).then_some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(content_type: &'static str, limit: usize) -> Correlator {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        Correlator::new(&headers, json!(7), limit).expect("a framed answer")
    }

    #[test]
    fn crlf_events_split_across_frames_correlate_by_id_within_the_limit() {
        let mut crlf = reader("text/event-stream; charset=utf-8", 1024);
        let first = crlf.feed(b"event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":6,");
        let second = crlf.feed(b"\"result\":{}}\r\n\r\nevent: message\r\ndata: {\"id\":7,");
        let third = crlf.feed(b"\"result\":{}}\r\n\r\n");
        let mut tight = reader("application/json", 8);
        let cut = tight.feed(br#"{"id":7,"result":{}}"#);
        assert_eq!(
            (first, second, third, crlf.done, cut, tight.done),
            (
                None,
                None,
                Some(json!({"id": 7, "result": {}})),
                true,
                None,
                true
            )
        );
    }
}
