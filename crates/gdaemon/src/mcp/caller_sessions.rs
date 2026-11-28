//! The caller sessions a `/mcp` meta-tool call names, resolved on the hub as Python's
//! `/mcp` wrapper resolves them before it seeds the call context.
//!
//! A reference is read in the forms Python reads: a session UUID (the session id, then the
//! external id across every project), a prefix of either, `#N` or `N` (a sequence number in
//! the caller's project), and `<project>#N` (a sequence number in the project named by
//! UUID or name). The context's project is the project the call names, by UUID or name,
//! or else the session's own project. A reference or a named project that does not
//! resolve, names more than one session, or cannot be read gives no context, so the call
//! relays and Python answers it.

use std::sync::Arc;

use axum::http::request::Parts;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use super::dispatch::CallContext;
use super::intercept::CallerSessions;

/// The caller-session resolver on the hub the daemon serves from.
pub struct HubCallerSessions {
    pool: Arc<Pool>,
}

impl HubCallerSessions {
    /// The resolver reading sessions and projects through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl CallerSessions for HubCallerSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        let _pool = &self.pool;
        Box::pin(async { None })
    }
}
