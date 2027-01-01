//! The rule calls a pass queued in `metadata.mcp_calls`, run after the pass as the session the
//! hook is bound to (src/gobby/hooks/dispatchers/mcp.py:280-537, rule_evaluator.py:58-172).
//!
//! The `_proxy` seam: `list_mcp_servers` reads the server inventory of the pass's project, and
//! `list_tools` and `get_tool_schema` read the native registry. A server or tool with no native
//! entry fails with fixed text, a difference from Python, which also lists the tools it serves
//! itself; any other name fails, as in Python. A schema read records its lease for the session
//! the calls run as, as the gateway's does (mcp/discovery.rs). The native list names its server,
//! where Python's text leaves the name blank. A call result reaches the answer as the text
//! Python's formatter gives it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_ingress::pipeline::rules::{
    CapturedResult, DiscoveryResults, HookDiscovery, process_dispatch_results,
};
use gobby_workflows::engine::driver::{
    BlockingBudget, DriverError, DriverOutcome, PassProject, SessionBinding,
};
use gobby_workflows::engine::lifecycle::tool_identity;
use gobby_workflows::engine::native_driver::{
    BlockAuditRow, DriverStore, HubDriverStore, InlineMcpDelivery, RESOLVED_PROJECT_PATH,
};
use gobby_workflows::engine::pass::{Outcome, PassDriver};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::inline_mcp::{BoundCallError, BoundCalls, caller};
use crate::hook_handlers::composer::provider_recovery::RecoveryJobs;
use crate::mcp::discovery;
use crate::mcp::dispatch::InstalledScope;
use crate::mcp::intercept::NativeTools;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::mcp::resolve;
use crate::mcp::routing::Dispatch;
use crate::mcp::server_inventory::ServerInventory;

mod text;

use text::QueuedText;

/// A call's own limit when its rule sets none (mcp.py:312).
const DEFAULT_CALL_LIMIT: Duration = Duration::from_secs(30);
const PROXY: &str = "_proxy";
const LIST_SERVERS: &str = "list_mcp_servers";
const PROXY_UNSERVED: &str = "the proxy does not serve this call to a hook yet";
/// The audit id of a block a call gave (rule_evaluator.py, the block_override branch).
const DISPATCH_BLOCK: &str = "hook-dispatch-safety";
const NO_SCOPE: &str = "the rule pass has no installed scope to classify a call by";

/// What one delivery's queue runs with: the admitted facts of its pass and the daemon's owners.
pub(super) struct QueuedPass<'a> {
    pub pool: &'a Arc<Pool>,
    pub tools: &'a NativeToolsSlot,
    /// The rule pass's own compiled pass, which classifies a memory write as the gateway does.
    /// Absent, only a `_proxy` call runs.
    pub pass: Option<Arc<PassDriver>>,
    /// Owns the background calls: they end when the door's lanes drop, or at daemon stop.
    pub recovery: &'a RecoveryJobs,
    pub budget: &'a BlockingBudget,
    pub session_id: Option<Uuid>,
    /// The bound row, as the door verified it against the delivery's agent.
    pub binding: Option<SessionBinding>,
    pub project: PassProject,
    pub checkout_origin: EpochScope,
    pub deadline: Instant,
}

/// One queued call as the pass wrote it (effects/external.rs `defer_mcp_call`).
struct Queued {
    server: String,
    tool: String,
    arguments: Map<String, Value>,
    limit: Option<Duration>,
    background: bool,
    inject_result: bool,
    block_on_failure: bool,
    block_on_success: bool,
}

impl Queued {
    fn read(call: &Value) -> Self {
        let text = |key: &str| call[key].as_str().unwrap_or_default().to_owned();
        let flag = |key: &str| call[key].as_bool().unwrap_or(false);
        Self {
            server: text("server"),
            tool: text("tool"),
            arguments: call["arguments"].as_object().cloned().unwrap_or_default(),
            limit: call["timeout_seconds"]
                .as_f64()
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
            background: flag("background"),
            inject_result: flag("inject_result"),
            block_on_failure: flag("block_on_failure"),
            block_on_success: flag("block_on_success"),
        }
    }

    /// mcp.py:311, :444: a result the hook needs keeps the call in the foreground.
    fn captured(&self) -> bool {
        self.inject_result || self.block_on_failure || self.block_on_success
    }
}

impl QueuedPass<'_> {
    /// Run the pass's queue and fold its results into the outcome. The resolved path the pass
    /// left in the event is read and removed first, whatever the queue holds. A result that
    /// cannot be read fails the pass, unless a call's block still holds.
    pub(super) async fn run(
        self,
        event: &mut HookEvent,
        mut outcome: DriverOutcome,
    ) -> Result<DriverOutcome, DriverError> {
        let project_path = match event.metadata.remove(RESOLVED_PROJECT_PATH) {
            Some(Value::String(path)) => Some(path),
            _ => None,
        };
        let calls = match outcome.response.metadata.get("mcp_calls") {
            Some(Value::Array(calls)) if !calls.is_empty() => calls.clone(),
            _ => return Ok(outcome),
        };
        let delivery = InlineMcpDelivery {
            session_id: self.session_id,
            binding: self.binding.clone(),
            project: self.project,
            checkout_origin: self.checkout_origin,
            deadline: self.deadline,
            prompt: event
                .data
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::to_owned),
            project_path,
        };
        let caller = caller(&delivery).map(|bound| bound.session_id);
        let bound = self.pass.as_ref().map(|pass| {
            let scope = Arc::new(InstalledScope::new(Arc::clone(pass), Arc::clone(self.pool)));
            BoundCalls::new(Arc::clone(self.pool), self.tools.clone(), scope, &delivery)
        });
        let tools = self.tools.get();
        let inventory = tools.as_deref().map(|tools| ServerInventory {
            pool: self.pool,
            registry: tools.registry(),
            worker: tools.worker_inventory(),
        });

        let mut results = Vec::new();
        let mut listed = false;
        for call in calls.iter().map(Queued::read) {
            // mcp.py:321-349: skipped even when required.
            if call.server.is_empty() || call.tool.is_empty() {
                tracing::warn!(target: "gobby.hooks", "queued tool call names no server or tool");
                continue;
            }
            if self.session_id.is_none() && !call.arguments.contains_key("session_id") {
                tracing::warn!(target: "gobby.hooks", "queued tool call has no session");
                continue;
            }
            let stop_at = self.budget.instant(self.deadline);
            // A `_proxy` call is a short read of the door's own inventory, run in place.
            if call.background && !call.captured() && call.server != PROXY {
                // No call starts after the hook's deadline, a background one included.
                if Instant::now() < stop_at {
                    match &bound {
                        Some(bound) => self.background(bound, call),
                        None => tracing::warn!(target: "gobby.hooks", "{NO_SCOPE}"),
                    }
                }
                continue;
            }
            let left = stop_at.saturating_duration_since(Instant::now());
            let limit = call.limit.unwrap_or(DEFAULT_CALL_LIMIT).min(left);
            let answer = if call.server == PROXY {
                let reads = Reads {
                    inventory: inventory.as_ref(),
                    tools: tools.as_deref(),
                    caller,
                };
                proxy(&call, reads, self.project, limit).await
            } else if let Some(bound) = &bound {
                bound
                    .call(&call.server, &call.tool, &call.arguments, Some(limit))
                    .await
            } else {
                Err(BoundCallError::NoResult(NO_SCOPE))
            };
            let (result, success) = match answer {
                Ok(result) => (result, true),
                Err(BoundCallError::Reported(answer)) => (answer, false),
                Err(BoundCallError::NoResult(_)) => (Value::Null, false),
            };
            listed |=
                success && call.inject_result && call.server == PROXY && call.tool == LIST_SERVERS;
            let stops = call.block_on_failure && !success;
            results.push(CapturedResult {
                server: call.server,
                tool: call.tool,
                result,
                success,
                inject_result: call.inject_result,
                block_on_failure: call.block_on_failure,
                block_on_success: call.block_on_success,
            });
            // mcp.py:472-473: later calls, background ones included, never start.
            if stops {
                break;
            }
        }

        let session = self.session_id.map(|id| id.to_string());
        let text = QueuedText::read(self.pool, caller, &outcome.staged_effects).await;
        match settle(session.as_deref(), &mut results, &text) {
            Settled::Pass(context) => {
                outcome.response.add_context(context, false);
                outcome.staged_effects = outcome.staged_effects.merge(&text.into_staged());
            }
            // The suggestions of the dropped text are not recorded; the pass's own staged
            // effects stay (decision 2).
            Settled::Block(block) => {
                if let Some(session_id) = self.session_id {
                    let tool = tool_identity(&event.data);
                    let row = BlockAuditRow {
                        rule_name: DISPATCH_BLOCK,
                        condition: None,
                        reason: block.reason.as_deref().unwrap_or_default(),
                    };
                    HubDriverStore::new(self.pool)
                        .audit(
                            session_id,
                            "-",
                            if tool.is_empty() { "-" } else { &tool },
                            &[row],
                        )
                        .await;
                }
                // rule_evaluator.py:155-167: the rules' context and rewritten input go with
                // their answer; the effects their pass staged stay with the receipt.
                outcome.response = *block;
                outcome.outcome = Outcome::Block;
            }
            Settled::Failed => return Err(DriverError::SeamUnavailable),
        }
        // The servers are listed only once a listing reached this hook.
        if listed && let Some(session_id) = self.session_id {
            outcome.staged_effects = outcome.staged_effects.merge(&StagedEffects {
                session_id: Some(json!(session_id)),
                session_variables: Some(json!({"servers_listed": true})),
                ..Default::default()
            });
        }
        Ok(outcome)
    }

    /// mcp.py:478-522: started and left to run with no limit of its own. It holds neither the
    /// session's slot nor the delivery's lease. Its log names the server, the tool and a class.
    fn background(&self, bound: &BoundCalls, call: Queued) {
        let calls = bound.clone();
        let job = FenceCapture::carry(async move {
            let class = match calls
                .call(&call.server, &call.tool, &call.arguments, None)
                .await
            {
                Ok(_) => return,
                Err(BoundCallError::Reported(_)) => "reported a failure",
                Err(BoundCallError::NoResult(_)) => "no result",
            };
            tracing::warn!(
                target: "gobby.hooks",
                server = %call.server,
                tool = %call.tool,
                class,
                "queued background tool call failed"
            );
        });
        if self.recovery.schedule(Duration::ZERO, job).is_err() {
            tracing::warn!(target: "gobby.hooks", "queued background tool call could not start");
        }
    }
}

/// What a `_proxy` call reads: the door's inventory and native tools, and the session the calls
/// run as.
struct Reads<'a> {
    inventory: Option<&'a ServerInventory<'a>>,
    tools: Option<&'a NativeTools>,
    caller: Option<Uuid>,
}

/// mcp.py:99-133, run on the door's own inventory and registry.
async fn proxy(
    call: &Queued,
    reads: Reads<'_>,
    project: PassProject,
    limit: Duration,
) -> Result<Value, BoundCallError> {
    // Python answers a failure the proxy reports as the call's result, so its text is the
    // block's reason.
    let reported =
        |error: String| BoundCallError::Reported(json!({"success": false, "error": error}));
    let argument = |key: &str| {
        call.arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    match call.tool.as_str() {
        LIST_SERVERS => {}
        "list_tools" => {
            return reads
                .tools
                .and_then(|tools| native_list(tools, argument("server_name")))
                .ok_or_else(|| reported(PROXY_UNSERVED.to_owned()));
        }
        "get_tool_schema" => {
            let (server, tool) = (argument("server_name"), argument("tool_name"));
            let tools = reads.tools;
            let Some((tools, schema)) = tools
                .and_then(|tools| native_schema(tools, server, tool).map(|schema| (tools, schema)))
            else {
                return Err(reported(PROXY_UNSERVED.to_owned()));
            };
            record_lease(tools, reads.caller, server, tool).await;
            return Ok(schema);
        }
        tool => return Err(reported(format!("Unknown _proxy tool: {tool}"))),
    }
    let Some(inventory) = reads.inventory else {
        return Err(BoundCallError::NoResult(
            "the tool is not available to this hook",
        ));
    };
    if limit.is_zero() {
        return Err(BoundCallError::NoResult("the call ran out of time"));
    }
    let key = if call.arguments.contains_key("name_filter") {
        "name_filter"
    } else {
        "filter"
    };
    let name_filter = call.arguments[key]
        .as_str()
        .filter(|filter| !filter.is_empty())
        .unwrap_or("*");
    let project = match project {
        PassProject::Project(project) => project,
        PassProject::GlobalOnly => GLOBAL_PROJECT_ID
            .parse()
            .map_err(|_| BoundCallError::NoResult("the call failed"))?,
    };
    match tokio::time::timeout(limit, inventory.list_servers(project, name_filter)).await {
        Ok(Some(listing)) => Ok(listing),
        Ok(None) => Err(BoundCallError::NoResult("the call failed")),
        Err(_) => Err(BoundCallError::NoResult("the call ran out of time")),
    }
}

/// `list_tools(server)` over the native registry: the alias's target's Native tools, each with
/// Python's brief, under the name the call gave. `None` when the server has no Native tool.
fn native_list(tools: &NativeTools, server: &str) -> Option<Value> {
    let target = resolve::resolve(tools.table(), server).server;
    let listed: Vec<Value> = tools
        .registry()
        .tools(&target)
        .filter(|tool| {
            matches!(
                tools.table().dispatch(&target, tool.name()),
                Dispatch::Native(_)
            )
        })
        .map(discovery::entry)
        .collect();
    if listed.is_empty() {
        return None;
    }
    let count = listed.len();
    Some(json!({"success": true, "server_name": server, "tools": listed, "tool_count": count}))
}

/// `get_tool_schema(server, tool)` over the native registry; `None` unless the routed tool is
/// Native.
fn native_schema(tools: &NativeTools, server: &str, tool: &str) -> Option<Value> {
    let target = resolve::routed(tools.table(), server, tool);
    let Dispatch::Native(_) = tools.table().resolved_dispatch(&target, tool) else {
        return None;
    };
    let registered = tools.registry().tool(&target, tool)?;
    Some(json!({"success": true, "tool": discovery::schema(registered)}))
}

/// The schema lease for the session the calls run as, under the name the call gave. Once the
/// hook's write fence was refused it is counted as not recorded, as the gateway counts a stale
/// session. A hook that calls as no session records none.
async fn record_lease(tools: &NativeTools, caller: Option<Uuid>, server: &str, tool: &str) {
    let (Some(leases), Some(session)) = (tools.leases(), caller) else {
        return;
    };
    if FenceCapture::current_refused() {
        leases.skip(server, tool);
    } else {
        leases.record(&session.to_string(), server, tool).await;
    }
}

/// How the queue's results end.
#[derive(Debug)]
enum Settled {
    /// The text the calls inject.
    Pass(Vec<ContextPart>),
    /// The first block in queue order, which replaces the answer.
    Block(Box<HookResponse>),
    /// A result could not be read and no call's block holds.
    Failed,
}

/// rule_evaluator.py:58-112 over the captured results. A result that cannot be read never
/// lifts a block: the calls' flags are read again without their text.
fn settle(
    session: Option<&str>,
    results: &mut [CapturedResult],
    formats: &dyn DiscoveryResults,
) -> Settled {
    let mut context = Vec::new();
    match process_dispatch_results(session, results, &mut context, formats) {
        Ok(None) => Settled::Pass(context),
        Ok(Some(block)) => Settled::Block(Box::new(block)),
        Err(_) => {
            for result in results.iter_mut() {
                result.inject_result = false;
            }
            match process_dispatch_results(None, results, &mut Vec::new(), formats) {
                Ok(Some(block)) => Settled::Block(Box::new(block)),
                _ => Settled::Failed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gobby_ingress::pipeline::DispatchError;

    use super::*;

    /// Results that reach the answer only as text, so an object result cannot be read.
    struct TextResults;

    impl DiscoveryResults for TextResults {
        fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
            result
                .result
                .as_str()
                .map(str::to_owned)
                .ok_or(DispatchError::SeamUnavailable)
        }

        fn suggested_names(&self, _: &str) -> Result<HashSet<String>, DispatchError> {
            Err(DispatchError::SeamUnavailable)
        }

        fn stage_suggested_names(&self, _: &str, _: &[String]) -> Result<(), DispatchError> {
            Err(DispatchError::SeamUnavailable)
        }
    }

    fn captured(tool: &str, result: Value, success: bool) -> CapturedResult {
        CapturedResult {
            server: "fixture-server".to_owned(),
            tool: tool.to_owned(),
            result,
            success,
            inject_result: false,
            block_on_failure: false,
            block_on_success: false,
        }
    }

    /// A result the answer cannot carry: only text reaches it.
    fn unreadable() -> CapturedResult {
        CapturedResult {
            inject_result: true,
            ..captured("unreadable", json!({"rows": ["not text"]}), true)
        }
    }

    fn required_failure() -> CapturedResult {
        CapturedResult {
            block_on_failure: true,
            ..captured(
                "required",
                json!({"success": false, "error": "fixture error"}),
                false,
            )
        }
    }

    fn reason(settled: Settled) -> String {
        match settled {
            Settled::Block(block) => block.reason.unwrap_or_default(),
            other => panic!("a block, got {other:?}"),
        }
    }

    /// Point B: the calls ran before their results were read, so a result the answer cannot
    /// carry never drops the block a required call gave.
    #[test]
    fn a_processing_error_after_the_calls_ran_still_holds_block_on_failure() {
        let failed = "Auto-heal prerequisite failed: fixture-server/required: fixture error";

        // Both results were captured; the unreadable one comes first.
        let mut results = [unreadable(), required_failure()];
        let settled = settle(Some("fixture-session"), &mut results, &TextResults);
        assert_eq!(reason(settled), failed);

        // A required failure ahead of an unreadable result blocks before it is read.
        let mut results = [required_failure(), unreadable()];
        let settled = settle(Some("fixture-session"), &mut results, &TextResults);
        assert_eq!(reason(settled), failed);

        // So does a call that blocks on success.
        let intercepted = CapturedResult {
            block_on_success: true,
            ..captured("intercepts", json!("fixture answer"), true)
        };
        let mut results = [intercepted, unreadable()];
        let settled = settle(Some("fixture-session"), &mut results, &TextResults);
        assert_eq!(
            reason(settled),
            "Intercepted by fixture-server/intercepts — see context below."
        );

        // With no block to hold, the unreadable result fails the pass.
        let mut results = [captured("plain", json!("ok"), true), unreadable()];
        let settled = settle(Some("fixture-session"), &mut results, &TextResults);
        assert!(matches!(settled, Settled::Failed), "{settled:?}");
    }
}
