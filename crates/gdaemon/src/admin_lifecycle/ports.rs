use std::fmt;
use std::sync::Arc;

use axum::http::{HeaderMap, Method, StatusCode};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use gobby_core::admission::AgentClaims;
use serde_json::Value;
use tokio::time::Instant;

use super::admission::Caller;
use super::handlers::RestartGate;
use crate::lifecycle::stop::control::StopControl;

pub struct AdminLifecyclePorts {
    pub cookie: Arc<dyn CookiePort>,
    pub managed: Arc<dyn ManagedActivationPort>,
    pub protected_runs: Arc<dyn ProtectedRunsPort>,
    pub start_proof: Arc<dyn StartProofPort>,
    pub notices: Arc<dyn NoticePort>,
    pub blockers: Arc<dyn BlockerCounts>,
    pub handoff: Arc<dyn HandoffGuardPort>,
    pub stop: StopControl,
    pub restart_gate: RestartGate,
    pub machine_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortUnavailable;

pub trait CookiePort: Send + Sync {
    fn session_live(&self, cookie: &str) -> BoxFuture<'_, Result<bool, PortUnavailable>>;
}

/// The signed restart's three headers. Its `Debug` renders none of them.
#[derive(PartialEq, Eq)]
pub struct SignedHeaders {
    pub payload: String,
    pub nonce: String,
    pub mac: String,
}

impl fmt::Debug for SignedHeaders {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SignedHeaders(..)")
    }
}

/// A request the worker's managed activation decides. Its `Debug` names the method and the
/// route and renders no credential, query or body.
#[derive(PartialEq, Eq)]
pub struct ManagedRequest {
    pub method: Method,
    pub raw_path: String,
    pub raw_query: Bytes,
    pub body: Bytes,
    pub signed: Option<SignedHeaders>,
    pub bearer: Option<String>,
    pub identity: HeaderMap,
}

impl fmt::Debug for ManagedRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedRequest")
            .field("method", &self.method)
            .field("raw_path", &self.raw_path)
            .field("raw_query_len", &self.raw_query.len())
            .field("body_len", &self.body.len())
            .field("signed", &self.signed.is_some())
            .field("bearer", &self.bearer.is_some())
            .field("identity", &self.identity.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum ManagedVerdict {
    Admitted,
    Refused { status: StatusCode, body: Value },
}

pub trait ManagedActivationPort: Send + Sync {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>>;
}

/// A signed activation whose proof verified and whose nonce is spent.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedActivation {
    /// The capability's verified claims.
    pub claims: AgentClaims,
    /// The signed operation, Python's `signed_route_operation` value.
    pub operation: &'static str,
    /// The token verification already accepted, as the agent bearer it encodes; never caller
    /// input. Only the interim worker binding reads it, and refuses without it. The
    /// CP-WAVE4-CUT rebind deletes this field with that binding (ruling 3e30e13f).
    pub bearer: Option<String>,
}

impl std::fmt::Debug for VerifiedActivation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedActivation")
            .field("claims", &self.claims)
            .field("operation", &self.operation)
            .field("bearer", &self.bearer.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The capability decision for a verified activation.
#[derive(Debug, Clone, PartialEq)]
pub enum CapabilityDecision {
    Allowed,
    Refused { status: StatusCode, body: Value },
}

/// Whether a verified managed caller may activate the daemon (Python's `claims_may_activate`).
/// Its owner is the AgentDefinitions seam (RULE-1H defines, AG-2 implements, HOOK-2 binds);
/// until HOOK-2 binds it, the decision is the worker op's, in bearer form, over identity headers
/// synthesized only from the verified claims (map-v2.md:2197-2212). A caller with no bound
/// port refuses: the decision never defaults to allowed.
pub trait ActivationCapabilityPort: Send + Sync {
    fn decide<'a>(
        &'a self,
        activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>>;
}

pub trait ProtectedRunsPort: Send + Sync {
    fn protected_runs(&self, caller: &Caller)
    -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>>;
}

pub trait StartProofPort: Send + Sync {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Hold,
    Back,
}

pub trait NoticePort: Send + Sync {
    fn send(&self, notice: Notice, deadline: Instant) -> BoxFuture<'_, ()>;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Blockers {
    pub agent_runs: i64,
    pub cron_runs: i64,
}

pub trait BlockerCounts: Send + Sync {
    fn counts(&self, machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>>;
}

/// Ownership of a held lease. Dropping it without release must roll it back.
pub trait HeldLease: Send {
    fn release(
        self: Box<Self>,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>>;
}

pub struct HandoffGuard(Box<dyn HeldLease>);

impl HandoffGuard {
    pub fn new(lease: Box<dyn HeldLease>) -> Self {
        Self(lease)
    }

    pub async fn release(self, deadline: Instant) -> Result<(), PortUnavailable> {
        self.0.release(deadline).await
    }
}

impl std::fmt::Debug for HandoffGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HandoffGuard")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardRefusal {
    Blocked(String),
    Unavailable,
}

pub trait HandoffGuardPort: Send + Sync {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>>;
}
