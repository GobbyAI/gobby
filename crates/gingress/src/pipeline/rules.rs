//! Hook-facing bridge over the shared rule driver and its captured effects.

use std::collections::HashSet;

use gobby_workflows::event::{ContextPart, HookResponse};
use serde_json::Value;

use super::DispatchError;

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedResult {
    pub server: String,
    pub tool: String,
    pub result: Value,
    pub success: bool,
    pub inject_result: bool,
    pub block_on_failure: bool,
    pub block_on_success: bool,
}

pub trait DiscoveryResults {
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError>;
    fn suggested_names(&self, session_id: &str) -> Result<HashSet<String>, DispatchError>;
    fn stage_suggested_names(
        &self,
        session_id: &str,
        names: &[String],
    ) -> Result<(), DispatchError>;
}

pub fn process_dispatch_results(
    _session_id: Option<&str>,
    _results: &mut [CapturedResult],
    _context: &mut Vec<ContextPart>,
    _discovery: &dyn DiscoveryResults,
) -> Result<Option<HookResponse>, DispatchError> {
    Err(DispatchError::SeamUnavailable)
}

/// Dormant driver binding. Missing native services never become an allow pass.
pub struct UnboundRuleDriver;

impl gobby_workflows::engine::driver::RuleDriver for UnboundRuleDriver {
    fn evaluate<'a>(
        &'a self,
        _input: gobby_workflows::engine::driver::DriverInput<'a>,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<
            gobby_workflows::engine::driver::DriverOutcome,
            gobby_workflows::engine::driver::DriverError,
        >,
    > {
        Box::pin(async { Err(gobby_workflows::engine::driver::DriverError::SeamUnavailable) })
    }

    fn outcome_snapshot(&self) -> gobby_workflows::engine::driver::OutcomeSnapshot {
        Default::default()
    }
}
