//! A rule's inline tool calls, run in-process as the session the hook is bound to
//! (`_build_inline_mcp_dispatcher`, src/gobby/hooks/factory.py:391-523).
//!
//! Unbound: every call fails, so a rule sees its prerequisite refused.

use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::mcp_injection_cache::{
    InlineMcp, InlineMcpCall, InlineMcpOutcome, LateMcpResult,
};
use gobby_workflows::engine::native_driver::InlineMcpDelivery;
use serde_json::{Map, Value};

use crate::mcp::registry_hook::NativeToolsSlot;

/// Runs the tool calls one delivery's rules make, as the session that delivery is bound to. It
/// alone fills the arguments and names the caller, and no rule judges the calls it runs.
pub(in crate::front_door) struct BoundCalls;

impl BoundCalls {
    pub(in crate::front_door) fn new(
        _tools: NativeToolsSlot,
        _delivery: &InlineMcpDelivery,
    ) -> Self {
        Self
    }

    /// The tool's result. A call that outlives `timeout` fails; the caller sets the limit, since
    /// a background call may outlive its hook, and `None` sets none.
    pub(in crate::front_door) async fn call(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: &Map<String, Value>,
        _timeout: Option<Duration>,
    ) -> Result<Value, BoundCallError> {
        Err(BoundCallError::NoResult(
            "inline tool calls are not bound on this door",
        ))
    }
}

/// Why a bound call did not succeed.
pub enum BoundCallError {
    /// The tool ran and answered that it failed. This is its whole answer.
    Reported(Value),
    /// No answer came back: the call was refused, failed or ran out of time. The text is fixed
    /// and never quotes the tool.
    NoResult(&'static str),
}

/// One delivery's inline tool port.
pub(in crate::front_door) struct InlineMcpPort {
    calls: BoundCalls,
    deadline: Instant,
}

impl InlineMcpPort {
    pub(in crate::front_door) fn new(tools: NativeToolsSlot, delivery: &InlineMcpDelivery) -> Self {
        Self {
            calls: BoundCalls::new(tools, delivery),
            deadline: delivery.deadline,
        }
    }
}

impl InlineMcp for InlineMcpPort {
    fn cached(&self, _call: &InlineMcpCall) -> bool {
        false
    }

    /// Limited by the call's own timeout, and always by the hook's deadline.
    fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome> {
        Box::pin(async move {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let limit = call
                .timeout_seconds
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .map_or(left, |own| own.min(left));
            match self
                .calls
                .call(&call.server, &call.tool, &call.arguments, Some(limit))
                .await
            {
                Ok(result) => InlineMcpOutcome::Succeeded(result),
                Err(BoundCallError::Reported(answer)) => InlineMcpOutcome::Failed(
                    answer
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned(),
                ),
                Err(BoundCallError::NoResult(reason)) => {
                    InlineMcpOutcome::Failed(reason.to_owned())
                }
            }
        })
    }

    fn format(&self, _server: &str, _tool: &str, _result: &Value) -> Option<String> {
        None
    }

    fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
        Box::pin(async { Vec::new() })
    }
}
