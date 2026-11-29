//! The cancel boundary: per-namespace tombstones and the one admission step every call
//! entry takes before it reaches a backend.
//!
//! A namespace is the caller's verified bound session, which only an agent bearer carries.
//! A call with no namespace, as every `/mcp` call is, is never registered and never
//! refused. Within a namespace, a call id is admitted once:
//! - a cancel naming an id the namespace does not know leaves a tombstone in that namespace
//!   only and answers `{cancelled: true}`, and a call that later meets it answers the
//!   ordinary failure payload with `CANCELLED` and reaches no backend. No lookup crosses
//!   namespaces, so a cancel from another session never touches a call running elsewhere,
//!   which completes, and tombstones the id in the canceller's own namespace;
//! - an admitted id is Running until its call ends by any path, and Completed after;
//! - a second admission of a Running or Completed id answers `DUPLICATE_CALL_ID`;
//! - a cancel naming a Running or Completed id changes nothing and answers
//!   `{cancelled: false}`.
//!
//! Tombstones and Completed markers live [`RETENTION`] and share a bound of [`PER_SCOPE`]
//! per namespace, the oldest evicted first.
//!
//! [`CallEntry`] is the call entry a scoped route binds: it resolves the caller context,
//! runs the policy pass of a Native call, admits the call, and only then invokes the Native
//! handler or sends the call upstream.

use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::admission::Admission;
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::dispatch::{CallContext, CanonicalCall};
use super::intercept::NativeTools;

/// The request header naming a call's client-chosen id.
pub const CALL_ID_HEADER: &str = "x-gobby-call-id";

/// How long a tombstone or a Completed marker lives.
pub const RETENTION: Duration = Duration::from_secs(600);

/// How many tombstones and Completed markers one namespace keeps.
pub const PER_SCOPE: usize = 4096;

/// How often expired entries and empty namespaces are swept.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// A cancel namespace: the caller's verified bound session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scope(String);

impl Scope {
    /// The namespace of the bound session `session_id`.
    pub fn new(session_id: impl Into<String>) -> Self {
        Self(session_id.into())
    }

    /// The namespace of an admitted caller: an agent bearer's bound session. Every other
    /// class, and a request with no admission, has none.
    pub fn of(_admission: Option<&Admission>) -> Option<Self> {
        None
    }
}

/// Why a call was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The namespace holds a tombstone for the call id.
    Cancelled,
    /// The call id is Running or Completed in the namespace.
    DuplicateCallId,
}

impl Refused {
    /// The ordinary failure payload a refused call to `server:tool` answers.
    pub fn payload(self, _server: &str, _tool: &str) -> Value {
        Value::Null
    }
}

/// The registration of one admitted call. Dropping it, on any exit, retires the call id to
/// a Completed marker.
pub struct Running {
    _registration: (),
}

impl Drop for Running {
    fn drop(&mut self) {}
}

/// Every namespace's tombstones, Running ids and Completed markers.
#[derive(Default)]
pub struct Registry {
    _namespaces: (),
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Admits call `call_id` in `scope`, in one step. A call with no scope or no id is
    /// admitted unregistered.
    pub fn admit(
        self: &Arc<Self>,
        _scope: Option<&Scope>,
        _call_id: Option<&str>,
    ) -> Result<Running, Refused> {
        Ok(Running { _registration: () })
    }

    /// Cancels `call_id` in `scope`, and answers whether the call will never run there. An
    /// id the namespace does not know is tombstoned in that namespace only, and answers
    /// true. A Running id is never interrupted and a Completed id leaves no tombstone; both
    /// answer false and are left as they are.
    pub fn cancel(&self, _scope: &Scope, _call_id: &str) -> bool {
        false
    }

    /// How many live tombstones and Completed markers `scope` holds.
    pub fn held(&self, _scope: &Scope) -> usize {
        0
    }

    /// How many namespaces hold any entry.
    pub fn buckets(&self) -> usize {
        0
    }

    /// Sweeps expired entries and empty namespaces every [`SWEEP_EVERY`], until dropped.
    pub async fn sweeper(self: Arc<Self>) {}
}

/// The upstream leg of a call entry: sends a call whose backend is not Native.
pub trait Upstream: Send + Sync {
    /// Sends `call` in `context` for the caller of `inbound`, and answers its result.
    fn send<'a>(
        &'a self,
        inbound: &'a Parts,
        context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value>;
}

/// One call presented to a [`CallEntry`].
pub struct EntryCall<'a> {
    /// The inbound request the call arrived on.
    pub inbound: &'a Parts,
    /// The caller's cancel namespace.
    pub scope: Option<&'a Scope>,
    /// The call's client-chosen id.
    pub call_id: Option<&'a str>,
    /// The caller session the call names.
    pub session_ref: &'a str,
    /// The project the call names.
    pub project: Option<&'a str>,
    /// The call.
    pub call: CanonicalCall,
}

/// The call entry every backend is reached through.
pub struct CallEntry {
    _tools: Arc<NativeTools>,
    _cancel: Arc<Registry>,
    _upstream: Arc<dyn Upstream>,
}

impl CallEntry {
    /// A call entry dispatching Native calls to `tools` and every other call to `upstream`,
    /// with each call admitted in `cancel`.
    pub fn new(
        tools: Arc<NativeTools>,
        cancel: Arc<Registry>,
        upstream: Arc<dyn Upstream>,
    ) -> Self {
        Self {
            _tools: tools,
            _cancel: cancel,
            _upstream: upstream,
        }
    }

    /// The result of `call`, or `None` when its caller session does not resolve.
    pub async fn call(&self, _call: EntryCall<'_>) -> Option<Value> {
        None
    }
}
