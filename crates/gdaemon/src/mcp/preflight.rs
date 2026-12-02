//! The preflight client: the policy pass a Native call takes before its dispatch, sent to
//! the worker's `mcp_tool_policy` op over the worker exchange.

use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value as Json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::authority::AuthorizedScope;
pub use super::dispatch::PolicyStamp;
use super::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::ExchangeClient;
use crate::lifecycle::worker_handshake::WorkerChannel;

/// How long a policy pass may take before the call answers that policy evaluation is
/// unavailable.
pub const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

/// The worker op the preflight client invokes.
pub const POLICY_OP: &str = "mcp_tool_policy";

/// How a call reached the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// A `call_tool` on `/mcp`.
    Mcp,
    /// `POST /api/mcp/tools/call`.
    RestCall,
    /// A per-tool REST route.
    RestPerTool,
    /// A call daemon-owned execution makes in process.
    InProcess,
}

/// The current worker exchange, as the backend supervisor publishes it: `Some` while a
/// generation is ready, `None` between generations.
pub struct WorkerHandle<C = WorkerLink> {
    current: watch::Receiver<Option<ExchangeClient<C>>>,
}

impl<C> WorkerHandle<C> {
    /// A handle reading the exchange `current` publishes.
    pub fn new(current: watch::Receiver<Option<ExchangeClient<C>>>) -> Self {
        Self { current }
    }

    /// The generation of the exchange published now, if any.
    pub fn generation(&self) -> Option<u64> {
        self.current
            .borrow()
            .as_ref()
            .map(ExchangeClient::generation)
    }
}

/// One before-phase request to the op.
#[derive(Debug, Clone, PartialEq)]
pub struct BeforeRequest {
    /// The call as the caller made it.
    pub call: CanonicalCall,
    /// The decided session.
    pub session_id: Option<String>,
    /// The decided project.
    pub project_id: Option<String>,
    /// The call's authority in its wire form, when it has one.
    pub authority: Option<Json>,
    /// Whether the call carries the CLI-internal marker.
    pub cli_internal: bool,
    /// Whether the op resolves the decided target and issues a ticket for it.
    pub resolve: bool,
}

impl BeforeRequest {
    /// The op's request object.
    pub fn to_wire(&self) -> Json {
        Json::Null
    }
}

/// What an allowing op decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowed {
    pub server_name: String,
    pub tool_name: String,
    pub arguments: Map<String, Json>,
    pub effective_session_id: Option<String>,
    pub project_id: Option<String>,
    pub dispatch_project_id: Option<String>,
    pub ticket: Option<String>,
    pub unresolved: Option<Json>,
}

/// The op's before-phase answer.
#[derive(Debug, Clone, PartialEq)]
pub enum BeforeReply {
    /// Dispatch the decided call.
    Allow(Box<Allowed>),
    /// A policy denial, with Python's payload.
    Deny(Json),
    /// An invalid call, with Python's payload.
    Invalid(Json),
    /// The op refused to evaluate, for this reason.
    Refused(String),
}

impl BeforeReply {
    /// The reply `reply` decodes to, or `None` when it fails the strict decode.
    pub fn decode(_reply: &Json) -> Option<BeforeReply> {
        None
    }
}

/// One after-phase request to the op.
#[derive(Debug, Clone, PartialEq)]
pub struct AfterRequest {
    /// The call as the caller made it.
    pub caller: CanonicalCall,
    /// The call as it was dispatched.
    pub dispatched: CanonicalCall,
    /// The scope the call was authorized and dispatched in.
    pub scope: AuthorizedScope,
    /// Whether the call carries the CLI-internal marker.
    pub cli_internal: bool,
    /// The dispatched result's type.
    pub result_type: String,
    /// The dispatched result.
    pub result: Json,
}

/// The op's after-phase answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfterReply {
    pub after_ran: bool,
    pub after_error: Option<String>,
    pub tracked: bool,
    pub refused: Option<String>,
}

/// Why a preflight exchange gave no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightError {
    /// Not implemented yet.
    NotYetBound,
    /// No exchange took the request, or it gave no reply in time.
    Unavailable,
    /// The reply failed the strict decode.
    Refused,
    /// The request exceeds the frame bound, so it was not sent.
    TooLarge,
}

/// Sends `request`'s before phase on the current exchange, to be written only before
/// `not_after`, and answers the decoded reply with the generation that carried it.
pub async fn before<C: WorkerChannel + Send + 'static>(
    _worker: &WorkerHandle<C>,
    _request: &BeforeRequest,
    _not_after: Instant,
) -> Result<(BeforeReply, u64), PreflightError> {
    Err(PreflightError::NotYetBound)
}

/// Sends `request`'s after phase on the current exchange under [`PREFLIGHT_TIMEOUT`].
pub async fn after<C: WorkerChannel + Send + 'static>(
    _worker: &WorkerHandle<C>,
    _request: &AfterRequest,
) -> Result<AfterReply, PreflightError> {
    Err(PreflightError::NotYetBound)
}

/// The outcome the gateway acts on for the op's `reply` to `request`.
pub fn outcome(
    _request: &BeforeRequest,
    _reply: &BeforeReply,
) -> Result<PolicyOutcome, PolicyError> {
    Err(PolicyError::Unavailable)
}

/// Whether a call served as `served` takes the policy pass.
pub fn pass_runs(_served: Served, _wrapper_marker: bool, _caller: &Caller) -> bool {
    false
}

/// The preflight client as the gateway's policy seam.
pub struct Preflight<C = WorkerLink> {
    worker: WorkerHandle<C>,
}

impl<C> Preflight<C> {
    /// The client sending its passes on the exchange `worker` publishes.
    pub fn new(worker: WorkerHandle<C>) -> Self {
        Self { worker }
    }
}

impl<C: WorkerChannel + Send + 'static> PreDispatch for Preflight<C> {
    fn deadline(&self) -> Duration {
        PREFLIGHT_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        let _current = self.worker.generation();
        Box::pin(async { Ok(PolicyOutcome::Deny(Json::Null)) })
    }
}
