//! The production helper host and the inline MCP port an admitted delivery lends its pass.

use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use uuid::Uuid;

use super::{CompiledRuleSource, DriverStore, InlineMcp, NativeRuleDriver, PassProject};
use crate::condition::helpers::{call_argument_helper, has_argument_helper};
use crate::condition::{Args, HelperError, HelperFuture};
use crate::engine::pass::{HelperContext, HelperHost};

/// The production helper host for the rule pass and the step check: it admits the shared
/// argument-only helpers, so a handler's `when` sees the rule pass's helper set
/// (templating.py:292-301). An unbound name fails with `HelperError`.
#[derive(Debug, Default)]
pub struct RuleHelpers;

impl RuleHelpers {
    pub fn new() -> Self {
        Self
    }
}

impl HelperHost for RuleHelpers {
    fn task_id<'a>(
        &'a self,
        _reference: &'a str,
    ) -> crate::condition::rule_queries::QueryFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    /// `datetime.now(UTC)`, read on each call (`time_windows.py:95`).
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Ok(chrono::Utc::now())
    }

    fn has_function(&self, name: &str) -> bool {
        has_argument_helper(name)
    }

    fn call<'a>(
        &'a self,
        _context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        Box::pin(
            async move { call_argument_helper(name, &args).unwrap_or(Err(HelperError::Exception)) },
        )
    }
}

/// The admitted facts an inline MCP port is built for. None comes from the hook's payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineMcpDelivery {
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub checkout_origin: EpochScope,
    pub deadline: Instant,
}

impl<S: CompiledRuleSource, T: DriverStore> NativeRuleDriver<S, T> {
    /// Bind the factory of one delivery's inline MCP port. It is asked once per delivery, and
    /// the pass and its lifecycle share the port it answers.
    pub fn with_inline_mcp(
        mut self,
        open: impl Fn(InlineMcpDelivery) -> Option<Box<dyn InlineMcp>> + Send + Sync + 'static,
    ) -> Self {
        self.open_inline_mcp = Some(Box::new(open));
        self
    }
}

/// The production helpers with one delivery's inline MCP port.
pub(super) struct DeliveryHelpers<'a>(pub(super) Option<&'a dyn InlineMcp>);

impl HelperHost for DeliveryHelpers<'_> {
    fn task_id<'a>(
        &'a self,
        reference: &'a str,
    ) -> crate::condition::rule_queries::QueryFuture<'a, Option<String>> {
        RuleHelpers.task_id(reference)
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        RuleHelpers.rule_now()
    }

    fn has_function(&self, name: &str) -> bool {
        RuleHelpers.has_function(name)
    }

    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        RuleHelpers.call(context, name, args)
    }

    fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
        self.0
    }
}
