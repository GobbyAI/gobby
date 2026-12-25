//! Declaration of the host port for inline `mcp_call` effects (effects.py:141-240) and the
//! host-owned injection cache with its late queue (mcp_injections.py). The host owns eligibility,
//! dispatch and its deadlines, the cache, the late queue and result formatting. Only the context
//! keying shared by the inline and late paths lives here; the daemon binds the port to its rule
//! pass.

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value as Json};
use uuid::Uuid;

use crate::definitions::Delivery;
use crate::event::ContextPart;

use super::lifecycle::truthy;
use super::receipt_effects::StagedEffects;

/// One `mcp_call` the pass offers the host to run inline.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineMcpCall {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub server: String,
    pub tool: String,
    /// The arguments with their top-level strings rendered.
    pub arguments: Map<String, Json>,
    pub background: bool,
    pub block_on_failure: bool,
    pub block_on_success: bool,
    pub timeout_seconds: Option<f64>,
    /// The variable a success sets true, present only when the rule may write it.
    pub success_variable: Option<String>,
    pub delivery: Delivery,
}

/// How an inline call ended.
#[derive(Debug, Clone, PartialEq)]
pub enum InlineMcpOutcome {
    Succeeded(Json),
    /// The call failed, timed out, was cancelled or had no dispatcher; the text is the error a
    /// `block_on_failure` gate reports.
    Failed(String),
    /// A cached call still running when the inline wait ended. The host may queue its result.
    Pending,
}

/// A cached result that filled after its inline wait ended.
#[derive(Debug, Clone, PartialEq)]
pub struct LateMcpResult {
    pub call: InlineMcpCall,
    pub result: Json,
}

/// The host's inline dispatcher and injection cache, bound to one hook's session.
pub trait InlineMcp: Send + Sync {
    /// Whether the host runs this call through its shared cache (mcp_injections.py:111-118).
    /// A cached call runs inline even when it is a background call.
    fn cached(&self, call: &InlineMcpCall) -> bool;

    fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome>;

    /// The context a result injects, or `None` (mcp_injections.py:446-489). It reads what the
    /// session was already shown. The error is the text a `block_on_failure` gate reports and
    /// never quotes the result.
    fn format<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        result: &'a Json,
    ) -> BoxFut<'a, Result<Option<String>, String>>;

    /// Removes and returns the unexpired late results queued for this session. The lifecycle asks
    /// only on a hook it finally allows and that carries model context, never in a pass.
    fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>>;

    /// Removes and returns what the formatted results staged for the delivery's receipt.
    fn take_staged(&self) -> StagedEffects {
        StagedEffects::default()
    }
}

/// The context part a result injects: none for a falsy result (mcp_injections.py:401-402) or
/// when the host formats nothing.
pub(super) async fn injected(
    port: &dyn InlineMcp,
    call: &InlineMcpCall,
    result: &Json,
) -> Result<Option<ContextPart>, String> {
    if !truthy(Some(result)) {
        return Ok(None);
    }
    let text = port.format(&call.server, &call.tool, result).await?;
    Ok(text.map(|text| (format!("mcp:{}/{}", call.server, call.tool), text)))
}
