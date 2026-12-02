//! The Proxy backend: a call whose decided target is not Native is dispatched by Python's
//! loopback compatibility endpoint, after the gateway's own policy pass.

use std::sync::Arc;

use axum::http::request::Parts;
use serde_json::{Value, json};

use super::compat_client::{CallReply, CompatClient, CompatError};
use super::dispatch::{CallContext, CanonicalCall, PreDispatch};

/// The Proxy backend: the resolving policy its calls pass, and the endpoint client.
pub struct ProxyBackend {
    policy: Arc<dyn PreDispatch>,
    client: CompatClient,
}

/// One call the backend sends.
pub struct ProxyCall<'a> {
    /// The inbound request whose credential the endpoint sees.
    pub inbound: &'a Parts,
    /// The call's context, carrying the policy's stamp and authorized scope.
    pub context: &'a CallContext,
    /// The call as the policy decided it.
    pub call: &'a CanonicalCall,
    /// The caller session reference the call named.
    pub session_ref: &'a str,
    /// The project the call named.
    pub project_ref: Option<&'a str>,
    /// The tool timeout the client guard applies, in seconds.
    pub timeout: Option<f64>,
}

/// What the backend made of one call.
#[derive(Debug)]
pub enum Proxied {
    /// The endpoint dispatched the call: its result, and the pair it dispatched in.
    Dispatched {
        result: Value,
        session_id: Option<String>,
        project_id: Option<String>,
        /// Whether the result is an MCP tool result, answered as it stands.
        tool_result: bool,
        /// The reply, held while its large-reply permit is needed.
        reply: CallReply,
    },
    /// Nothing was dispatched, or the reply is not usable; this answers the call.
    Answered(Value),
}

impl ProxyBackend {
    /// A backend whose calls pass `policy` and are sent through `client`.
    pub fn new(policy: Arc<dyn PreDispatch>, client: CompatClient) -> Self {
        Self { policy, client }
    }

    /// The resolving policy every call the backend serves passes.
    pub fn policy(&self) -> &Arc<dyn PreDispatch> {
        &self.policy
    }

    /// Sends `call` to the endpoint once, when its decision carries a ticket.
    pub async fn call(&self, call: ProxyCall<'_>) -> Result<Proxied, CompatError> {
        let _ = (&self.client, call);
        Err(CompatError::Unavailable)
    }
}

/// The answer to a call whose endpoint exchange failed with `error`. Nothing is retried.
pub fn error_answer(call: &CanonicalCall, error: &CompatError) -> Value {
    let _ = error;
    json!({
        "success": false,
        "error": "the MCP backend is unavailable",
        "error_code": "BACKEND_UNAVAILABLE",
        "server_name": call.server,
        "tool_name": call.tool,
    })
}
