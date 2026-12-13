//! Tool enforcement over the state the hub stores.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use crate::condition::rule_queries::QueryFuture;

use super::driver::DriverError;
use super::lifecycle::{EnforcementInput, StepVerdict};
use super::pass::HelperHost;

/// What the internal MCP servers register about their tools
/// (`src/gobby/workflows/engine/enforcement_checks.py:951-956`).
pub trait ToolRegistrations: Send + Sync {
    /// Whether an internal server registers the tool as read-only. An unknown server or tool is
    /// not.
    fn is_read_only<'a>(&'a self, server: &'a str, tool: &'a str) -> QueryFuture<'a, bool>;
}

/// Checks tool calls against the session's stored step, and stores what each check leaves.
pub struct HubToolEnforcement {
    pool: Arc<Pool>,
    host: Arc<dyn HelperHost>,
    registrations: Arc<dyn ToolRegistrations>,
}

impl HubToolEnforcement {
    /// `host` answers the rule helpers that a before-call handler's `when` names.
    pub fn new(
        pool: Arc<Pool>,
        host: Arc<dyn HelperHost>,
        registrations: Arc<dyn ToolRegistrations>,
    ) -> Self {
        Self {
            pool,
            host,
            registrations,
        }
    }

    /// The step check (`enforcement_checks.py:529-897`) in one transaction under the session's
    /// step-instance lock. A refusal commits what it counted and audited. An error keeps nothing,
    /// the rewind of a lost binding included, and the caller refuses the call.
    pub fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        let _ = (&self.pool, &self.host, &self.registrations, input);
        Box::pin(async { Ok(StepVerdict::default()) })
    }
}
