//! Interception: which `/mcp` requests the gateway serves natively.
//!
//! A request is served natively only when every one of these holds; any other request is
//! relayed whole, so Python answers it exactly as it does without the gateway:
//! - the front door admitted it with an API key or a class A cookie;
//! - it is a POST whose `mcp-protocol-version` is absent or a handshake version;
//! - its `mcp-session-id` names an Open entry of the session table owned by this request's
//!   credential;
//! - its body is within the size limit and passes every SDK check, ending in one JSON-RPC
//!   request;
//! - that request is `tools/call` of the `call_tool` meta-tool;
//! - the inner server:tool is compiled Native, and the caller session the call names
//!   resolves;
//! - the liveness probe of the session passes.
//!
//! The listener's [`NativeRuntime`](super::runtime::NativeRuntime) holds the [`NativeTools`]
//! the gateway dispatches to, with the host policy and the session table, all built once at
//! start.

use std::sync::Arc;

use axum::http::request::Parts;
use gobby_core::mcp::ToolRegistry;
use gobby_core::route_family::BoxFut;

use super::dispatch::{CallContext, PostDispatch};
use super::routing::BackendTable;

/// Resolves the caller session a `call_tool` names, under Python's caller-session rules.
pub trait CallerSessions: Send + Sync {
    /// The context of the caller session `reference` names for the request `inbound`: the
    /// session id and the session's project, or `project` when the call names one. `None`
    /// when either reference does not resolve or cannot be read, so the call relays.
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>>;
}

/// What the gateway dispatches to natively: the composed registry, each tool's compiled
/// backend with the bound policy, the caller-session resolver and the post-dispatch hook.
pub struct NativeTools {
    registry: ToolRegistry,
    table: BackendTable,
    sessions: Arc<dyn CallerSessions>,
    post_dispatch: Option<Arc<dyn PostDispatch>>,
}

impl NativeTools {
    /// Native tools over `registry`, routed by `table`, with caller sessions resolved by
    /// `sessions` and no post-dispatch hook bound.
    pub fn new(
        registry: ToolRegistry,
        table: BackendTable,
        sessions: Arc<dyn CallerSessions>,
    ) -> Self {
        Self {
            registry,
            table,
            sessions,
            post_dispatch: None,
        }
    }

    /// These tools with `hook` called once after every native dispatch.
    pub fn with_post_dispatch(mut self, hook: Arc<dyn PostDispatch>) -> Self {
        self.post_dispatch = Some(hook);
        self
    }

    /// The composed registry native dispatch calls into.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Each tool's compiled backend.
    pub fn table(&self) -> &BackendTable {
        &self.table
    }

    /// The caller-session resolver.
    pub fn sessions(&self) -> &Arc<dyn CallerSessions> {
        &self.sessions
    }

    /// The post-dispatch hook, when one is bound.
    pub fn post_dispatch(&self) -> Option<&Arc<dyn PostDispatch>> {
        self.post_dispatch.as_ref()
    }
}
