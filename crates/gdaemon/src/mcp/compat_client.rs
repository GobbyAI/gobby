//! The gateway's client for Python's loopback compatibility endpoint.
//!
//! Every request goes through the front door's internal caller, so the backend sees only
//! the credential the front door verified on the inbound request. A daemon-owned call goes
//! through the fixed-destination forward with its typed authority.

use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use serde::Serialize;
use serde_json::Value as Json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::authority::DaemonOwnedAuthority;
use crate::front_door::internal_call::InternalCaller;

/// The largest `tools/call` reply the gateway reads.
pub const CALL_REPLY_MAX_BYTES: usize = 512 * 1024 * 1024;
/// A reply above this size holds a large-reply permit while it is materialized.
pub const LARGE_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// How many large replies the gateway holds at once.
pub const LARGE_REPLY_PERMITS: usize = 2;

/// Why a compatibility request gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompatError {
    /// The endpoint could not be reached, and nothing was sent.
    Unavailable,
    /// A request with no effect got no answer in time.
    Timeout,
    /// The call may have run; its reply was lost.
    DispatchUnknown,
    /// The endpoint refused with this status and body.
    Status(u16, Json),
    /// The reply exceeds its bound.
    TooLarge,
    /// The reply did not decode.
    Decode,
    /// The caller's credential has no outbound form.
    NoOutboundForm,
}

/// A `tools/context` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContextReq {
    /// `rest` or `mcp`.
    pub surface: String,
    /// The call's arguments.
    pub arguments: Json,
    /// The REST request body, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Json>,
    /// The session reference the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The project the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// The caller context the endpoint derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextReply {
    /// The effective session.
    pub session_id: Option<String>,
    /// The caller's project.
    pub project_id: Option<String>,
    /// The project a dispatch would run in.
    pub dispatch_project_id: Option<String>,
}

/// A `tools/list` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListReq {
    /// The server to list, or every server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// The caller's session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The caller's project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Whether the brief form is asked for.
    pub brief: bool,
}

/// A `tools/schema` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SchemaReq {
    /// The tool's server.
    pub server_name: String,
    /// The tool.
    pub tool_name: String,
    /// The caller's project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// The session and project a policy pass decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DecidedPair {
    /// The decided session.
    pub session_id: Option<String>,
    /// The decided project.
    pub project_id: Option<String>,
}

/// A `tools/call` request. It has no authority field: only the daemon-owned forward writes
/// one, from its typed argument.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CallReq {
    /// `rest` or `mcp`; a daemon-owned call is always `daemon`.
    pub surface: String,
    /// The tool's server.
    pub server_name: String,
    /// The tool.
    pub tool_name: String,
    /// The call's arguments.
    pub arguments: Json,
    /// The REST request body, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Json>,
    /// The session reference the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The project the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The pair a policy pass decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided: Option<DecidedPair>,
    /// The policy ticket of a prepared call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepared: Option<PreparedTicket>,
    /// The tool timeout, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    /// Whether the call is CLI-internal.
    pub cli_internal: bool,
}

/// A prepared call's policy ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreparedTicket {
    /// The ticket id.
    pub ticket: String,
}

/// A `tools/call` reply. A large reply holds its permit until it is dropped.
#[derive(Debug)]
pub struct CallReply {
    /// The decoded reply.
    pub reply: Json,
    permit: Option<OwnedSemaphorePermit>,
}

impl CallReply {
    /// Whether the reply holds a large-reply permit.
    pub fn holds_large_permit(&self) -> bool {
        self.permit.is_some()
    }
}

/// The client for the compatibility endpoint.
pub struct CompatClient {
    caller: InternalCaller,
    slack: Duration,
    route_deadline: Duration,
    call_reply_max: usize,
    large_reply_bytes: usize,
    large: Arc<Semaphore>,
}

impl CompatClient {
    /// A client over `caller` reading `tools/call` replies up to `call_reply_max` bytes,
    /// with `large_reply_permits` large replies at once.
    pub fn new(caller: InternalCaller, call_reply_max: usize, large_reply_permits: usize) -> Self {
        Self {
            caller,
            slack: Duration::from_secs(5),
            route_deadline: Duration::from_secs(30),
            call_reply_max,
            large_reply_bytes: LARGE_REPLY_BYTES,
            large: Arc::new(Semaphore::new(large_reply_permits)),
        }
    }

    /// The same client with a reply above `bytes` taking a large-reply permit.
    pub fn with_large_reply_bytes(mut self, bytes: usize) -> Self {
        self.large_reply_bytes = bytes;
        self
    }

    /// The same client with `slack` over each call's tool timeout, and `route_deadline`
    /// for every other route.
    pub fn with_deadlines(mut self, slack: Duration, route_deadline: Duration) -> Self {
        self.slack = slack;
        self.route_deadline = route_deadline;
        self
    }

    /// The caller context the endpoint derives for the inbound caller.
    pub async fn context(
        &self,
        _inbound: &Parts,
        _req: ContextReq,
    ) -> Result<ContextReply, CompatError> {
        let _ = (
            &self.caller,
            self.slack,
            self.route_deadline,
            self.call_reply_max,
        );
        let _ = (self.large_reply_bytes, &self.large);
        Err(CompatError::Unavailable)
    }

    /// The endpoint's tool list for the inbound caller.
    pub async fn list(&self, _inbound: &Parts, _req: ListReq) -> Result<Json, CompatError> {
        Err(CompatError::Unavailable)
    }

    /// The endpoint's tool schema for the inbound caller.
    pub async fn schema(&self, _inbound: &Parts, _req: SchemaReq) -> Result<Json, CompatError> {
        Err(CompatError::Unavailable)
    }

    /// One tool call for the inbound caller.
    pub async fn call(&self, _inbound: &Parts, _req: CallReq) -> Result<CallReply, CompatError> {
        Err(CompatError::Unavailable)
    }

    /// One daemon-owned tool call under `authority`.
    pub async fn call_daemon_owned(
        &self,
        _authority: &DaemonOwnedAuthority,
        _req: CallReq,
    ) -> Result<CallReply, CompatError> {
        Err(CompatError::Unavailable)
    }
}
