//! The calls a caller presents to a [`CallEntry`](super::CallEntry).

use axum::http::request::Parts;
use serde_json::Value;

use super::Scope;
use crate::mcp::authority::DaemonOwnedAuthority;
use crate::mcp::dispatch::{CallContext, CanonicalCall};
use crate::mcp::preflight::Served;

/// One call presented to a [`CallEntry`](super::CallEntry).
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

/// One call daemon-owned execution makes in process.
pub struct InProcessCall<'a> {
    /// The daemon-owned authority the call runs under.
    pub authority: DaemonOwnedAuthority,
    /// The step's session.
    pub session_id: Option<&'a str>,
    /// The step's project.
    pub project_id: Option<&'a str>,
    /// The call.
    pub call: CanonicalCall,
}

/// One call a REST route presents to a [`CallEntry`](super::CallEntry).
pub struct RestEntryCall<'a> {
    /// The inbound request the call arrived on.
    pub inbound: &'a Parts,
    /// The caller's cancel namespace.
    pub scope: Option<&'a Scope>,
    /// The call's client-chosen id.
    pub call_id: Option<&'a str>,
    /// The call's context: its authority, and the scope when no pass runs on a Native call.
    pub context: CallContext,
    /// The route the call arrived on.
    pub served: Served,
    /// Whether the policy pass runs.
    pub pass_runs: bool,
    /// Whether a large result is offloaded.
    pub offload: bool,
    /// Whether the call is a CLI's internal call.
    pub cli_internal: bool,
    /// The intent the call names.
    pub intent: Option<&'a str>,
    /// The tool timeout a Proxy call is sent with, in seconds.
    pub timeout: Option<f64>,
    /// The route's request body.
    pub body: &'a Value,
    /// The call, under the server its route resolved.
    pub call: CanonicalCall,
    /// The server name the caller gave, which completion sees.
    pub caller_server: String,
}
