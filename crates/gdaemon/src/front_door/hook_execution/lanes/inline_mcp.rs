//! A rule's inline tool calls, run in-process as the session the hook is bound to
//! (`_build_inline_mcp_dispatcher`, src/gobby/hooks/factory.py:391-523).
//!
//! A successful call injects the text `_append_injected_mcp_result` would
//! (mcp_injections.py:446-489), through one record of what the bound session was already shown.
//! The record is read once per delivery, for the session the calls run as, and only that session
//! stages it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::admission::{AgentClaims, InProcessDispatchError};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::{PassProject, SessionBinding};
use gobby_workflows::engine::mcp_injection_cache::{
    InlineMcp, InlineMcpCall, InlineMcpOutcome, LateMcpResult,
};
use gobby_workflows::engine::native_driver::InlineMcpDelivery;
use gobby_workflows::engine::observers::{HubObserverReads, ObserverRead};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::engine::shown_items::{RECORD_VARIABLES, ShownItems};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::mcp::authority::{AuthorityClass, EffectAuthority};
use crate::mcp::dispatch::InstalledScope;
use crate::mcp::in_process::{
    DEFAULT_CREDENTIAL_TTL, HOOK_NO_CALLER, HookProxyCall, call_for_hook_session, call_for_operator,
};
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
const NO_CALLER: &str = "the hook has no session to call as";

tokio::task_local! {
    /// Who the inline calls of the rule pass being evaluated run as. It ends with the pass, and
    /// no spawned task inherits it. A pass without a value runs them as [`InlineCaller::Bound`].
    pub(in crate::front_door) static INLINE_CALLER: InlineCaller;
}

/// Who a rule pass runs its inline calls as. One value per pass, so an agent's pass never
/// carries an operator, nor an operator's pass an agent.
#[derive(Clone)]
pub(in crate::front_door) enum InlineCaller {
    /// The admitted hook door's pass, with its verified claims. A tokenless local hook has none.
    Hook(Option<AgentClaims>),
    /// The API key or browser user whose gateway call the pass decides. Its calls run under that
    /// authority for the decided session, and never as the session.
    Operator(EffectAuthority),
    /// The session the pass is bound to, on tools the daemon runs itself, while its row still
    /// names exactly this run, or none.
    BoundRun(Option<Uuid>),
    /// The session the pass is bound to, on tools the daemon runs itself.
    Bound,
}

impl InlineCaller {
    /// The caller of a gateway pass, from the authority its call was verified with and the `run`
    /// of the row the pass was decided for.
    pub(in crate::front_door) fn of_gateway(
        authority: Option<&EffectAuthority>,
        run: Option<Uuid>,
    ) -> Self {
        authority
            .filter(|authority| {
                matches!(
                    authority.class(),
                    AuthorityClass::ApiKey | AuthorityClass::Browser
                )
            })
            .map_or(Self::BoundRun(run), |authority| {
                Self::Operator(authority.clone())
            })
    }

    /// The caller of the calls an admitted hook queues, held to the run its claims name, if any.
    pub(in crate::front_door) fn of_queue(agent: Option<&AgentClaims>) -> Self {
        claimed_run(agent).map_or(Self::Bound, Self::BoundRun)
    }

    /// The run the bound row must still name when a call runs. `None` asks nothing of it.
    fn expected_run(&self) -> Option<Option<Uuid>> {
        match self {
            Self::Hook(agent) => claimed_run(agent.as_ref()),
            Self::BoundRun(run) => Some(*run),
            Self::Operator(_) | Self::Bound => None,
        }
    }
}

/// The run verified claims name, if they name one. The pass has already matched it to the row,
/// so it parses.
fn claimed_run(agent: Option<&AgentClaims>) -> Option<Option<Uuid>> {
    let run = agent?.agent_run_id.as_deref()?;
    Some(Uuid::parse_str(run).ok())
}

#[derive(Clone, Copy)]
struct InlineLimits {
    wait: Duration,
    shared: Duration,
    credential_ttl: i64,
}

impl Default for InlineLimits {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(10),
            shared: Duration::from_secs(30),
            credential_ttl: DEFAULT_CREDENTIAL_TTL,
        }
    }
}

impl InlineLimits {
    fn read(values: &Map<String, Value>) -> Result<Self, &'static str> {
        let defaults = Self::default();
        let duration = |key, default, max| match values.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_f64()
                .filter(|value| *value > 0.0 && *value <= max)
                .and_then(|value| Duration::try_from_secs_f64(value).ok())
                .ok_or(key),
        };
        const TTL: &str = "hooks.inline_mcp_credential_ttl_seconds";
        let credential_ttl = match values.get(TTL) {
            None => defaults.credential_ttl,
            Some(value) => value
                .as_i64()
                .filter(|value| (1..=60).contains(value))
                .ok_or(TTL)?,
        };
        Ok(Self {
            wait: duration("hooks.inline_mcp_wait_seconds", defaults.wait, 30.0)?,
            shared: duration(
                "hooks.inline_mcp_shared_timeout_seconds",
                defaults.shared,
                120.0,
            )?,
            credential_ttl,
        })
    }
}

/// Runs the tool calls one delivery's rules make, as the session that delivery is bound to. It
/// alone fills the arguments and names the caller, and no rule judges the calls it runs.
#[derive(Clone)]
pub(in crate::front_door) struct BoundCalls {
    pool: Arc<Pool>,
    tools: NativeToolsSlot,
    /// The gateway's installed-scope evaluator, which classifies a Native memory write.
    scope: Arc<InstalledScope>,
    /// The row the calls run as, or an operator's calls run for. Absent, every call fails.
    session: Option<SessionBinding>,
    caller: InlineCaller,
    limits: Result<InlineLimits, &'static str>,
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
        let inline_caller = INLINE_CALLER
            .try_with(Clone::clone)
            .unwrap_or(InlineCaller::Bound);
        let session = match &inline_caller {
            InlineCaller::Operator(_) => decided_session(delivery),
            InlineCaller::Hook(_) | InlineCaller::BoundRun(_) | InlineCaller::Bound => {
                caller(delivery)
            }
        };
        Self {
            pool,
            tools,
            scope,
            session,
            caller: inline_caller,
            limits: Ok(InlineLimits::default()),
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
        let limits = self.limits.map_err(BoundCallError::NoResult)?;
        let out_of_time = || BoundCallError::NoResult("the call ran out of time");
        // A timeout polls its call once before it looks at the clock.
        if timeout.is_some_and(|limit| limit.is_zero()) {
            return Err(out_of_time());
        }
        let filled = self.filled(session, arguments);
        // Keep both dispatch branches out of the inline rule's timeout future.
        let call = Box::pin(async {
            let (agent, credential_ttl) = match &self.caller {
                InlineCaller::Operator(operator) => {
                    return call_for_operator(
                        &self.pool,
                        &self.tools,
                        operator,
                        session,
                        (server, tool),
                        (filled, arguments),
                        timeout,
                    )
                    .await;
                }
                InlineCaller::Hook(agent) => (agent.as_ref(), Some(limits.credential_ttl)),
                InlineCaller::BoundRun(_) | InlineCaller::Bound => (None, None),
            };
            let proxy = Some(HookProxyCall {
                agent,
                rule_arguments: Some(arguments),
                timeout,
                credential_ttl,
            });
            call_for_hook_session(
                &self.pool,
                &self.tools,
                session,
                (server, tool),
                filled,
                (
                    &self.scope,
                    tokio::time::Instant::now() + scope_budget(timeout),
                    self.caller.expected_run(),
                    proxy,
                ),
            )
            .await
        });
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

/// The row a delivery's calls run as, and the only one whose record they read and stage. A
/// caller is named only for a hook of this machine, in the row's own project, whose verified
/// agent, if any, is the row's.
pub(in crate::front_door) fn caller(delivery: &InlineMcpDelivery) -> Option<SessionBinding> {
    decided_session(delivery).filter(|bound| bound.agent_matches)
}

/// The stored row of the session and project a delivery was decided for, on this machine. It says
/// nothing of an agent, so only an operator, who never runs as the row, may use it alone.
fn decided_session(delivery: &InlineMcpDelivery) -> Option<SessionBinding> {
    delivery.binding.clone().filter(|bound| {
        delivery.checkout_origin == EpochScope::Local
            && delivery.session_id == Some(bound.session_id)
            && delivery.project == PassProject::Project(bound.project_id)
    })
}

/// The fixed text of a call that got no answer. It never quotes the tool or the backend.
fn refusal(error: &InProcessDispatchError) -> &'static str {
    match error {
        InProcessDispatchError::Refused {
            code: HOOK_NO_CALLER,
            ..
        } => NO_CALLER,
        InProcessDispatchError::SeamUnavailable => "the tool is not available to this hook",
        InProcessDispatchError::ArgumentsRefused(_) => "the call's arguments were refused",
        InProcessDispatchError::Unauthorized | InProcessDispatchError::Refused { .. } => {
            "the hook's session may not make this call"
        }
        InProcessDispatchError::Timeout => "the call ran out of time",
        InProcessDispatchError::DispatchUnknown => "the call may have run but its answer was lost",
        InProcessDispatchError::Status { .. } => "the compatibility endpoint refused the call",
        InProcessDispatchError::TooLarge => "the call or its answer exceeded its size limit",
        InProcessDispatchError::Decode => "the call's answer could not be decoded",
        InProcessDispatchError::NoOutboundForm => "the call has no compatible credential",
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
    /// What the bound session was already shown, read on the first formatted result.
    shown: Mutex<Option<ShownItems>>,
}

impl InlineMcpPort {
    pub(in crate::front_door) fn with_config(mut self, values: &Map<String, Value>) -> Self {
        self.calls.limits = InlineLimits::read(values);
        self
    }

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
            shown: Mutex::new(None),
        }
    }

    /// The record, held only between awaits.
    fn shown(&self) -> MutexGuard<'_, Option<ShownItems>> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the calls run as an operator. The session then shares no result of theirs.
    fn for_operator(&self) -> bool {
        matches!(self.calls.caller, InlineCaller::Operator(_))
    }

    /// The record of the session the calls run as. Without one, for an operator, or when the
    /// read fails, every item shows and nothing is staged (C1, C5).
    async fn read_shown(&self) -> ShownItems {
        let Some(session) = self.calls.session.as_ref().filter(|_| !self.for_operator()) else {
            return ShownItems::sessionless();
        };
        let reads = HubObserverReads::new(Arc::clone(&self.calls.pool));
        match reads
            .variable_subset(session.session_id, &RECORD_VARIABLES)
            .await
        {
            ObserverRead::Available(committed) => ShownItems::read(session.session_id, committed),
            ObserverRead::Missing => ShownItems::read(session.session_id, Map::new()),
            ObserverRead::Unavailable | ObserverRead::Deadline => {
                tracing::debug!(target: "gobby.hooks", "the shown-item record could not be read");
                ShownItems::unread(session.session_id)
            }
        }
    }

    /// A cached call: an earlier result, or the answer of the one shared run, which goes on in
    /// its own task when this hook stops waiting (mcp_injections.py:130-226).
    async fn shared(&self, call: &InlineMcpCall) -> InlineMcpOutcome {
        let Some(session) = &self.calls.session else {
            warn_failed(call, &BoundCallError::NoResult(NO_CALLER));
            return InlineMcpOutcome::Failed(NO_CALLER.to_owned());
        };
        let limits = match self.calls.limits {
            Ok(limits) => limits,
            Err(key) => {
                warn_failed(call, &BoundCallError::NoResult(key));
                return InlineMcpOutcome::Failed(key.to_owned());
            }
        };
        let key = CallKey::new(session.session_id, call);
        let wait = own_limit(call)
            .filter(|own| !own.is_zero())
            .map_or(limits.wait, |own| own.min(limits.wait));
        let running = match self.results.lookup(&key, Instant::now() + wait) {
            Lookup::Filled(result) => return InlineMcpOutcome::Succeeded(result),
            Lookup::Running(running) => running,
            Lookup::Started(run, running) => {
                let (calls, call) = (self.calls.clone(), call.clone());
                // The call's writes keep the write fence binding its hook entered with.
                tokio::spawn(FenceCapture::carry(async move {
                    let limit = Some(limits.shared);
                    let answer = calls
                        .call(&call.server, &call.tool, &call.arguments, limit)
                        .await;
                    match answer {
                        Ok(result) => run.fill(result),
                        Err(error) => warn_failed(&call, &error),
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
        !self.for_operator()
            && !call.block_on_failure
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
            let cap = self
                .calls
                .limits
                .map_or(left, |limits| left.min(limits.wait));
            let limit = own_limit(call).map_or(cap, |own| own.min(cap));
            let answer = self
                .calls
                .call(&call.server, &call.tool, &call.arguments, Some(limit))
                .await;
            let error = match answer {
                Ok(result) => return InlineMcpOutcome::Succeeded(result),
                Err(error) => error,
            };
            warn_failed(call, &error);
            let reason = match error {
                BoundCallError::Reported(answer) => answer
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                BoundCallError::NoResult(reason) => reason.to_owned(),
            };
            InlineMcpOutcome::Failed(reason)
        })
    }

    fn format<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        result: &'a Value,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            if self.shown().is_none() {
                let read = self.read_shown().await;
                self.shown().get_or_insert(read);
            }
            let mut shown = self.shown();
            let record = shown.get_or_insert_with(ShownItems::sessionless);
            record.inline_text(server, tool, result).map_err(|error| {
                // The error names the tool and never quotes the result.
                tracing::warn!(
                    target: "gobby.hooks",
                    server = %server,
                    tool = %tool,
                    "inline tool result could not be formatted"
                );
                error.to_string()
            })
        })
    }

    fn take_staged(&self) -> StagedEffects {
        self.shown()
            .as_mut()
            .map(ShownItems::take_staged)
            .unwrap_or_default()
    }

    /// Only a hook that may call as the session is given the session's late results.
    fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
        Box::pin(async move {
            let session = self.calls.session.as_ref();
            session
                .filter(|_| !self.for_operator())
                .map(|session| self.results.take_late(session.session_id))
                .unwrap_or_default()
        })
    }
}

fn own_limit(call: &InlineMcpCall) -> Option<Duration> {
    call.timeout_seconds
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
}

fn warn_failed(call: &InlineMcpCall, error: &BoundCallError) {
    let (variant, reason) = match error {
        BoundCallError::Reported(_) => ("Reported", "the tool reported a failure"),
        BoundCallError::NoResult(reason) => ("NoResult", *reason),
    };
    tracing::warn!(
        target: "gobby.hooks",
        server = %call.server,
        tool = %call.tool,
        rule = %call.rule_name,
        variant,
        reason,
        "inline tool call failed"
    );
}

#[cfg(test)]
mod tests;
