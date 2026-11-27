//! The gateway's `/mcp` session table: which Python sessions the gateway may serve
//! natively, for whom, and whether they are still live.
//!
//! An entry is created only when a relayed `initialize` from an API key or a class A cookie
//! is answered with the JSON-RPC result that correlates with it. It carries the owner key
//! of the credential that opened it and a snapshot of the backend status watch taken
//! before the `initialize` was forwarded. It is dropped on a confirmed DELETE, any relayed
//! 404 for its session, any backend status publish since its snapshot, and idle expiry.
//!
//! Before any native effect the gateway probes the session with a JSON-RPC `ping` to
//! Python on the current request's credentials. Only the correlated `ping` result yields a
//! [`Ticket`], and [`SessionTable::check`] and [`SessionTable::commit`] fence each effect
//! on that ticket in one step each.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Extensions, Response, StatusCode};
use gobby_core::admission::InternalCall;
use gobby_core::family::BackendStatus;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::sync::watch;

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
        let _ = extensions;
        None
    }
}

/// A test hook awaited after the probe and before the commit of a native effect.
pub trait EffectBarrier: Send + Sync {
    /// Runs in the gap between the probe that issued `ticket` and its commit.
    fn between<'a>(&'a self, ticket: &'a Ticket) -> BoxFut<'a, ()>;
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
        self.backend.has_changed().unwrap_or(true)
    }
}

/// An entry's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryState {
    /// Servable.
    Open,
    /// A tracked DELETE is in flight.
    Closing,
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
        self.backend.has_changed().unwrap_or(true)
    }
}

/// The entry a ticket names is gone, closing, moved on, or its backend changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

/// Holds one native effect in its entry's in-flight count until dropped.
#[derive(Debug)]
pub struct EffectGuard {
    _private: (),
}

/// Holds one relayed request in its entry's in-flight count until dropped; its drop is
/// the entry's last request time.
#[derive(Debug)]
pub struct RequestGuard {
    _private: (),
}

/// Holds one open relayed GET stream on its entry until dropped.
#[derive(Debug)]
pub struct StreamGuard {
    _private: (),
}

impl Drop for EffectGuard {
    /// Releases the effect from its entry's in-flight count.
    fn drop(&mut self) {}
}

impl Drop for RequestGuard {
    /// Releases the request from its entry's in-flight count and records when it ended.
    fn drop(&mut self) {}
}

impl Drop for StreamGuard {
    /// Releases the stream from its entry.
    fn drop(&mut self) {}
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
    /// The settlement this answer gives.
    pub fn settlement(&self) -> Settlement {
        Settlement::Ambiguous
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

/// The gateway's session table.
pub struct SessionTable {
    backend: watch::Receiver<BackendStatus>,
    internal: Arc<dyn InternalCall>,
    barrier: Option<Arc<dyn EffectBarrier>>,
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
        let _ = (session_id, owner, snapshot);
        None
    }

    /// The entry for `session_id`, if one is held.
    pub fn entry(&self, session_id: &str) -> Option<EntryView> {
        let _ = session_id;
        None
    }

    /// How many entries are held.
    pub fn len(&self) -> usize {
        0
    }

    /// Whether no entry is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `session_id` names a live Open entry whose owner key is `owner`.
    pub fn serves(&self, session_id: &str, owner: &OwnerKey) -> bool {
        let _ = (session_id, owner);
        false
    }

    /// Sends one `ping` in `session_id` to Python on `inbound`'s credentials and judges its
    /// correlated result.
    pub async fn probe(&self, inbound: &Parts, session_id: &str) -> ProbeOutcome {
        let _ = (&self.internal, inbound, session_id);
        ProbeOutcome::Relay
    }

    /// The fence before the policy pass.
    pub fn check(&self, ticket: &Ticket) -> Result<(), Stale> {
        let _ = ticket;
        Err(Stale)
    }

    /// The fence immediately before a native effect.
    pub fn commit(&self, ticket: &Ticket) -> Result<EffectGuard, Stale> {
        let _ = ticket;
        Err(Stale)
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
        let _ = (session_id, owner);
        None
    }

    /// Settles a tracked DELETE on its answer.
    pub fn settle_delete(&self, token: DeleteToken, answer: DeleteAnswer) {
        let _ = (token.incarnation, token.token, answer);
    }

    /// Drops the entry for `session_id` after a relayed 404 for it.
    pub fn relayed_not_found(&self, session_id: &str) {
        let _ = session_id;
    }

    /// Counts a relayed request on `session_id`'s entry until the guard drops.
    pub fn request(&self, session_id: &str) -> Option<RequestGuard> {
        let _ = session_id;
        None
    }

    /// Counts an open relayed GET stream on `session_id`'s entry until the guard drops.
    pub fn stream(&self, session_id: &str) -> Option<StreamGuard> {
        let _ = session_id;
        None
    }

    /// Removes every entry whose backend changed and every idle one. Returns how many it
    /// removed.
    pub fn sweep(&self) -> usize {
        0
    }

    /// The cleanup task: removes dead entries on every backend status publish.
    pub fn cleanup(self: Arc<Self>) -> BoxFut<'static, ()> {
        Box::pin(async {})
    }

    /// Streams a relayed `initialize` answer to the client unchanged, publishing an entry
    /// when its correlated result is seen within [`HANDSHAKE_LIMIT`].
    pub fn tee_initialize(
        self: &Arc<Self>,
        pending: PendingInitialize,
        response: Response<Body>,
    ) -> Response<Body> {
        let _ = pending;
        response
    }
}

/// The MCP SDK's answer for a session that does not exist.
pub fn session_not_found() -> Response<Body> {
    Response::new(Body::empty())
}
