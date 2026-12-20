//! A rule's inline tool calls, run in-process as the session the hook is bound to
//! (`_build_inline_mcp_dispatcher`, src/gobby/hooks/factory.py:391-523).
//!
//! A successful call injects no text yet: `format` answers `None`. Missing are the discovery
//! result format (src/gobby/hooks/dispatchers/mcp.py:150), the review lesson guidance and the
//! memory index, the last two with their record of what a session was already shown
//! (src/gobby/workflows/engine/delivery_formatting.py). No door is activated before they land.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::admission::InProcessDispatchError;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::{PassProject, SessionBinding};
use gobby_workflows::engine::mcp_injection_cache::{
    InlineMcp, InlineMcpCall, InlineMcpOutcome, LateMcpResult,
};
use gobby_workflows::engine::native_driver::InlineMcpDelivery;
use serde_json::{Map, Value};

use crate::mcp::dispatch::InstalledScope;
use crate::mcp::in_process::call_for_hook_session;
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;
use crate::mcp::registry_hook::NativeToolsSlot;

mod results;

use results::{CallKey, InlineResults, Lookup};

/// Gobby's own tools whose results a session's hooks share (mcp_injections.py:31-38).
const CACHED_TOOLS: [(&str, &str); 4] = [
    ("gobby-memory", "surface_memories"),
    ("gobby-review-learning", "recall_review_lessons_by_class"),
    ("gobby-review-learning", "recall_review_lessons_for_files"),
    ("gobby-skills", "list_hubs"),
];
/// How long a hook waits for a cached call, which goes on without it (mcp_injections.py:42).
const INLINE_WAIT: Duration = Duration::from_secs(10);
/// How long a cached call may run (mcp_injections.py:43).
const CACHED_CALL_LIMIT: Duration = Duration::from_secs(30);
const NO_CALLER: &str = "the hook has no session to call as";

/// Runs the tool calls one delivery's rules make, as the session that delivery is bound to. It
/// alone fills the arguments and names the caller, and no rule judges the calls it runs.
#[derive(Clone)]
pub(in crate::front_door) struct BoundCalls {
    pool: Arc<Pool>,
    tools: NativeToolsSlot,
    /// The gateway's installed-scope evaluator, which classifies a Native memory write.
    scope: Arc<InstalledScope>,
    /// The row the calls run as. Absent, every call fails.
    session: Option<SessionBinding>,
    prompt: Option<String>,
    project_path: Option<String>,
}

impl BoundCalls {
    pub(in crate::front_door) fn new(
        pool: Arc<Pool>,
        tools: NativeToolsSlot,
        scope: Arc<InstalledScope>,
        delivery: &InlineMcpDelivery,
    ) -> Self {
        // A caller is named only for a hook of this machine, in the row's own project, whose
        // verified agent, if any, is the row's.
        let session = delivery.binding.clone().filter(|bound| {
            bound.agent_matches
                && delivery.checkout_origin == EpochScope::Local
                && delivery.session_id == Some(bound.session_id)
                && delivery.project == PassProject::Project(bound.project_id)
        });
        Self {
            pool,
            tools,
            scope,
            session,
            prompt: delivery.prompt.clone(),
            project_path: delivery.project_path.clone(),
        }
    }

    /// The tool's result. A call that outlives `timeout` is cancelled and fails; the caller sets
    /// the limit, since a background call may outlive its hook, and `None` sets none.
    pub(in crate::front_door) async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: &Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, BoundCallError> {
        let Some(session) = &self.session else {
            return Err(BoundCallError::NoResult(NO_CALLER));
        };
        let out_of_time = || BoundCallError::NoResult("the call ran out of time");
        // A timeout polls its call once before it looks at the clock.
        if timeout.is_some_and(|limit| limit.is_zero()) {
            return Err(out_of_time());
        }
        let arguments = self.filled(session, arguments);
        let call = call_for_hook_session(
            &self.pool,
            &self.tools,
            session,
            (server, tool),
            arguments,
            (
                &self.scope,
                tokio::time::Instant::now() + scope_budget(timeout),
            ),
        );
        let answer = match timeout {
            // Dropping the call at its limit cancels it, as Python does.
            Some(limit) => tokio::time::timeout(limit, call)
                .await
                .map_err(|_| out_of_time())?,
            None => call.await,
        };
        match answer {
            Ok(Value::Null) => Err(BoundCallError::NoResult("no result")),
            Ok(answer) if answer.get("success") == Some(&Value::Bool(false)) => {
                Err(BoundCallError::Reported(answer))
            }
            Ok(answer) => Ok(answer),
            Err(error) => Err(BoundCallError::NoResult(refusal(&error))),
        }
    }

    /// The call's arguments with the hook's own facts where the rule gave none
    /// (factory.py:430-447, :461-466).
    fn filled(
        &self,
        session: &SessionBinding,
        arguments: &Map<String, Value>,
    ) -> Map<String, Value> {
        let blank = |value: &Value| value.is_null() || value.as_str() == Some("");
        let mut filled = arguments.clone();
        filled
            .entry("session_id")
            .or_insert_with(|| session.session_id.to_string().into());
        if filled.get("prompt_text").is_none_or(Value::is_null) {
            filled.remove("prompt_text");
            if let Some(prompt) = &self.prompt {
                filled.insert("prompt_text".to_owned(), prompt.clone().into());
            }
        }
        if filled.get("project_path").is_none_or(blank)
            && let Some(path) = &self.project_path
        {
            filled.insert("project_path".to_owned(), path.clone().into());
        }
        let prompt = filled.get("prompt_text").filter(|prompt| !blank(prompt));
        if let Some(prompt) = prompt.cloned() {
            filled.entry("query").or_insert(prompt);
        }
        filled
    }
}

/// The fixed text of a call that got no answer. It never quotes the tool or the backend.
fn refusal(error: &InProcessDispatchError) -> &'static str {
    match error {
        InProcessDispatchError::SeamUnavailable => "the tool is not available to this hook",
        InProcessDispatchError::ArgumentsRefused(_) => "the call's arguments were refused",
        InProcessDispatchError::Unauthorized | InProcessDispatchError::Refused { .. } => {
            "the hook's session may not make this call"
        }
        _ => "the call failed",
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

/// How long a memory write's scope evaluation may take: the policy's own limit, or the call's
/// `timeout` when that is shorter.
fn scope_budget(timeout: Option<Duration>) -> Duration {
    timeout.map_or(PREFLIGHT_TIMEOUT, |limit| limit.min(PREFLIGHT_TIMEOUT))
}

/// One delivery's inline tool port.
pub(in crate::front_door) struct InlineMcpPort {
    calls: BoundCalls,
    results: Arc<InlineResults>,
    deadline: Instant,
}

impl InlineMcpPort {
    pub(in crate::front_door) fn new(
        pool: Arc<Pool>,
        tools: NativeToolsSlot,
        scope: Arc<InstalledScope>,
        results: Arc<InlineResults>,
        delivery: &InlineMcpDelivery,
    ) -> Self {
        Self {
            calls: BoundCalls::new(pool, tools, scope, delivery),
            results,
            deadline: delivery.deadline,
        }
    }

    /// A cached call: an earlier result, or the answer of the one shared run, which goes on in
    /// its own task when this hook stops waiting (mcp_injections.py:130-226).
    async fn shared(&self, call: &InlineMcpCall) -> InlineMcpOutcome {
        let Some(session) = &self.calls.session else {
            return InlineMcpOutcome::Failed(NO_CALLER.to_owned());
        };
        let key = CallKey::new(session.session_id, call);
        let wait = own_limit(call)
            .filter(|own| !own.is_zero())
            .map_or(INLINE_WAIT, |own| own.min(INLINE_WAIT));
        let running = match self.results.lookup(&key, Instant::now() + wait) {
            Lookup::Filled(result) => return InlineMcpOutcome::Succeeded(result),
            Lookup::Running(running) => running,
            Lookup::Started(run, running) => {
                let (calls, call) = (self.calls.clone(), call.clone());
                // The call's writes keep the write fence binding its hook entered with.
                tokio::spawn(FenceCapture::carry(async move {
                    let limit = Some(CACHED_CALL_LIMIT);
                    let answer = calls
                        .call(&call.server, &call.tool, &call.arguments, limit)
                        .await;
                    match answer {
                        Ok(result) => run.fill(result),
                        Err(_) => warn_failed(&call),
                    }
                }));
                running
            }
        };
        running.wait(self.deadline).await;
        self.results.settle(&key, call)
    }
}

impl InlineMcp for InlineMcpPort {
    fn cached(&self, call: &InlineMcpCall) -> bool {
        !call.block_on_failure
            && !call.block_on_success
            && CACHED_TOOLS.contains(&(call.server.as_str(), call.tool.as_str()))
    }

    /// Limited by the call's own timeout, and always by the delivery's deadline.
    fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome> {
        Box::pin(async move {
            if self.cached(call) {
                return self.shared(call).await;
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            let limit = own_limit(call).map_or(left, |own| own.min(left));
            let answer = self
                .calls
                .call(&call.server, &call.tool, &call.arguments, Some(limit))
                .await;
            let error = match answer {
                Ok(result) => return InlineMcpOutcome::Succeeded(result),
                Err(BoundCallError::Reported(answer)) => answer
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                Err(BoundCallError::NoResult(reason)) => reason.to_owned(),
            };
            warn_failed(call);
            InlineMcpOutcome::Failed(error)
        })
    }

    fn format<'a>(
        &'a self,
        _server: &'a str,
        _tool: &'a str,
        _result: &'a Value,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Only a hook that may call as the session is given the session's late results.
    fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
        Box::pin(async move {
            let session = self.calls.session.as_ref();
            session
                .map(|session| self.results.take_late(session.session_id))
                .unwrap_or_default()
        })
    }
}

fn own_limit(call: &InlineMcpCall) -> Option<Duration> {
    call.timeout_seconds
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
}

/// The tool's own error stays out of the log.
fn warn_failed(call: &InlineMcpCall) {
    tracing::warn!(
        target: "gobby.hooks",
        server = %call.server,
        tool = %call.tool,
        rule = %call.rule_name,
        "inline tool call failed"
    );
}

#[cfg(test)]
mod tests;
