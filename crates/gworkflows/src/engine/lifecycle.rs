//! The native rule lifecycle around one rule pass: `RuleEngine.evaluate`'s hardcoded order
//! (core.py:274-805), with the ordinary observer dispatch that precedes it
//! (workflows/hooks.py:687-696).
//!
//! Green 10 implements the steps the lifecycle contract tests pin: observer dispatch and its
//! deltas, trigger resolution and the compact bypass, blocked-tool retry accounting, the
//! edit/write mark, the turn-start reset and initial discovery, agent then step tool
//! enforcement, the stop overrides, after-tool recovery, the deferred proxy hooks with the
//! post-rewrite recheck and block-only replay, and response assembly. The rest of the order is
//! owed and listed in docs/port/record.md (RULE-1B debt, "Lifecycle owed").
//!
//! Every seam is constructor-injected; none has a production default.

mod current_step;
mod dirty_facts;
mod ledger_reconcile;
mod recovery;
mod repeat_reason;
mod response;
mod review_facts;
mod rewrite;
pub(in crate::engine) mod state;
mod stop_accounting;
mod stop_analysis;
mod stop_refusal;
mod triggers;
mod unclaimed_work;

use std::sync::Arc;
use std::time::Instant;

use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::ActiveStepInstance;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::definitions::{Delivery, RuleTriggerEvent};
use crate::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};

use super::driver::{DriverError, DriverOutcome, PassProject};
use super::eval_context;
use super::facts::stop_wait::{StopWaitFacts, stop_wait_facts};
use super::mcp_injection_cache::injected;
use super::native_driver::{DriverLifecycle, LifecycleContext, PassMode, PassRunner};
use super::observers::{ObservationKind, ObserverResult, Observers};
use super::pass::{CheckoutHelpers, DeferredProxyHook, GATE_HEADER, Outcome};
use super::tool_class::ToolClassPolicy;
pub use current_step::HubActiveStepRead;
pub(super) use current_step::read_error;
pub use ledger_reconcile::git_activity_detected;
pub use recovery::tool_identity;
pub(super) use recovery::{gobby_proxy_suffix, is_gobby_call_tool};
use response::Assembly;
use rewrite::{Recheck, Rewrite};
use state::State;
pub(super) use state::{agent_context_key, truthy};

/// The variable the terminal observer refreshes (observer_terminal_hosting.py:10, :18).
const TERMINAL_HOSTED: &str = "native_terminal_hosted";
/// The rule name Python audits a proxy hook's block under (core.py:722-729).
const PROXY_STAGE: &str = "rtk-pipeline";

/// One tool call as enforcement sees it. `data` and `variables` are the lifecycle's current
/// values; `event.data` is the driver's prepared input, which a rewrite leaves stale.
#[derive(Clone, Copy)]
pub struct EnforcementInput<'a> {
    pub event: &'a HookEvent,
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub tool_classes: &'a ToolClassPolicy,
    pub data: &'a Map<String, Value>,
    pub variables: &'a Map<String, Value>,
}

impl<'a> EnforcementInput<'a> {
    fn new(
        context: &LifecycleContext<'a>,
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
    ) -> Self {
        Self {
            event: context.event,
            session_id: context.session_id,
            project: context.project,
            tool_classes: context.tool_classes,
            data,
            variables,
        }
    }
}

/// An enforcement block: the rule name Python finalizes it under (core.py:543-600) and the
/// reason the caller reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcementDenial {
    pub rule_name: &'static str,
    pub reason: String,
    pub record: DenialRecord,
}

/// What the denial count and the step audit keep of a refusal (enforcement_checks.py:224-267,
/// enforcement_audit.py:40-58).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DenialRecord {
    /// The counted rule. Several share one `rule_name`.
    pub rule: &'static str,
    pub target: String,
    /// The `server:tool` a step refusal is audited under. Agent refusals are not audited.
    pub mcp_key: Option<String>,
}

impl EnforcementDenial {
    fn into_response(self) -> HookResponse {
        HookResponse {
            decision: HookDecision::Block,
            reason: Some(self.reason),
            ..Default::default()
        }
    }
}

/// Load the active step. When supplied, session variables enable a projected binding check.
pub trait ActiveStepRead: Send + Sync {
    fn read<'a>(
        &'a self,
        session_id: Uuid,
        session_variables: Option<&'a Map<String, Value>>,
    ) -> BoxFut<'a, Result<Option<ActiveStepInstance>, DriverError>>;

    fn complete<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepCompletion, DriverError>> {
        Box::pin(async { Ok(StepCompletion::default()) })
    }

    fn pending_notices(
        self: Arc<Self>,
        _session_id: Uuid,
    ) -> crate::engine::native_driver::StepNoticeRead {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[derive(Default)]
pub struct StepCompletion {
    pub changes: Map<String, Value>,
    pub notice: Option<String>,
    pub processed: bool,
}

/// Agent then step tool enforcement on the current input (core.py:541-602, :746-781).
pub trait ToolEnforcement: Send + Sync {
    /// The agent-level check, including an unresolved named definition. `base_merge_write`
    /// admits a base-merge write; the post-rewrite recheck never passes it (ruling 16).
    fn agent<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>>;
    /// `checkout` answers the checkout helpers that a before-call handler's `when` names.
    fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>>;
}

/// The step check's answer. Its session variable writes stand on a refusal too
/// (enforcement_handlers.py:118-198).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepVerdict {
    pub denial: Option<EnforcementDenial>,
    pub changes: Map<String, Value>,
}

/// The deferred proxy-hook outcome: unchanged, the changed tool input, or a denial.
#[derive(Debug, Clone, PartialEq)]
pub enum ProxyResult {
    Unchanged,
    Changed(Map<String, Value>),
    Block(Box<HookResponse>),
}

/// What the deferred proxy hooks see of their event.
#[derive(Debug, Clone, Copy)]
pub struct ProxyContext<'a> {
    pub source: SessionSource,
    pub cwd: Option<&'a str>,
    /// The delivery came from a node's checkout. Its command passes through unchanged.
    pub node_origin: bool,
    pub deadline: Instant,
}

/// Runs the proxy hooks the first pass deferred (core.py:717-721).
pub trait ProxyHooks: Send + Sync {
    fn run<'a>(
        &'a self,
        hooks: &'a [DeferredProxyHook],
        data: &'a Map<String, Value>,
        context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>>;
}

/// The engine process that owns a pending edit/write mark (event_utils.py:157-160). A mark
/// another process recorded has lost its outcome and is settled, never inherited.
pub trait ProcessIdentity: Send + Sync {
    fn token(&self) -> String;
}

/// The lifecycle over its injected seams.
pub struct NativeLifecycle {
    observers: Arc<dyn Observers>,
    enforcement: Arc<dyn ToolEnforcement>,
    proxies: Arc<dyn ProxyHooks>,
    process: Arc<dyn ProcessIdentity>,
    active_step: Option<Arc<dyn ActiveStepRead>>,
}

impl NativeLifecycle {
    /// Attach the active-step owner to this lifecycle.
    pub fn with_active_step_read(mut self, reader: Arc<dyn ActiveStepRead>) -> Self {
        self.active_step = Some(reader);
        self
    }

    pub fn new(
        observers: Arc<dyn Observers>,
        enforcement: Arc<dyn ToolEnforcement>,
        proxies: Arc<dyn ProxyHooks>,
        process: Arc<dyn ProcessIdentity>,
    ) -> Self {
        Self {
            observers,
            enforcement,
            proxies,
            process,
            active_step: None,
        }
    }

    async fn evaluate(
        &self,
        context: LifecycleContext<'_>,
        pass: &mut dyn PassRunner,
    ) -> Result<DriverOutcome, DriverError> {
        let event = context.event;
        let mut data = event.data.clone();
        let mut state = State::new(context.variables.clone(), &data, context.session_id);
        if let Some(reader) = self.active_step.as_deref() {
            current_step::inject(reader, &context, &mut state).await?;
        }
        // hooks.py:581-620 builds these facts, and applies their releases, before the observers.
        let ownership = eval_context::ownership_facts(&context, pass, &data).await;
        let review = review_facts::supply(&context, pass).await;

        // Observers run first, each over the variables the previous one left
        // (observer_dispatch.py:74-191). An ordinary failure is recorded and skipped; a
        // deadline ends the event before the pass.
        let mut reconcile_failed = false;
        for kind in triggers::observation_kinds(event.event_type) {
            // observer_terminal_hosting.py:10 pops the key before anything can fail, so it is
            // absent for the rest of the evaluation unless the observer writes it; the pop is
            // never persisted (ruling 98321e8a).
            if kind == ObservationKind::Terminal {
                state.pop(TERMINAL_HOSTED);
            }
            let observed = if kind == ObservationKind::Commit {
                self.observers
                    .observe_commit(event, &state.vars, context.session_id, pass)
                    .await
            } else {
                self.observers
                    .observe(kind, event, &state.vars, context.session_id)
                    .await
            };
            match observed {
                ObserverResult::Changed(delta) => state.absorb(delta),
                // The observed claim id rides to the persistence fence on every response path
                // (observers.py:256 sets it in the event metadata; hooks.py:849 reads it).
                ObserverResult::ClaimObserved { delta, task_id } => {
                    state.observed_claim = Some(task_id);
                    state.absorb(delta);
                }
                // Writes made in place before a raise are kept (observer_dispatch.py:71-89;
                // hooks.py:687-700 persists the post-observer diff).
                ObserverResult::FailedAfter(delta) => {
                    reconcile_failed |= kind == ObservationKind::ClaimedTasks;
                    state.absorb(delta);
                }
                ObserverResult::Failed => reconcile_failed |= kind == ObservationKind::ClaimedTasks,
                ObserverResult::Unchanged => {}
                ObserverResult::Deadline => return Err(DriverError::DeadlineExceeded),
            }
        }
        // hooks.py:696-712.
        if reconcile_failed && event.event_type == HookEventType::Stop {
            return Ok(stop_refusal::refuse(pass, &data, state));
        }
        // hooks.py:714-737 releases clean ledger paths after git activity, before any fact.
        ledger_reconcile::reconcile(&context, pass, &mut state).await?;
        // hooks.py:774-795 reads and latches before the rule pass and its early returns.
        let unclaimed = unclaimed_work::observe(&context, pass, &mut state).await;

        // core.py:280-306.
        let mut rule_events = triggers::resolve_rule_events(event.event_type, event.source);
        if event.event_type == HookEventType::PostCompact && event.source == SessionSource::Grok {
            triggers::default_compact_source(&mut data)?;
        }
        triggers::apply_compact_bypass(&mut state, &mut rule_events);
        if event.event_type == HookEventType::PreCompact && triggers::is_manual_compact(&data) {
            triggers::arm_compact_bypass(&mut state);
        }
        if rule_events.is_empty() {
            return Ok(outcome(HookResponse::default(), state, Outcome::ZeroMatch));
        }
        // core.py:308-330.
        let stored = state.get("project");
        if let Some(project) = eval_context::resolve_project(&context, pass, &data, stored).await? {
            state.set("project", project);
        }
        if !context.config.enforcement_enabled {
            return Ok(outcome(HookResponse::default(), state, Outcome::ZeroMatch));
        }
        let survey = context.config.survey.is_active(state.get("project"));
        state.set(eval_context::SURVEY_ACTIVE, survey.into());
        let before_tool = event.event_type == HookEventType::BeforeTool;
        // core.py:316-319 reads the triggers left after the compact bypass.
        let turn_end = rule_events.contains(&RuleTriggerEvent::TurnEnd);
        let turn_start = rule_events.contains(&RuleTriggerEvent::TurnStart);
        let subagent_stop =
            event.event_type == HookEventType::SubagentStop && state.has_agent_context();
        let token = self.process.token();

        // core.py:421-479.
        state.ensure_scope();
        let mut armed = false;
        let mut mcp_calls = Vec::new();
        if before_tool {
            recovery::charge_retry(&mut state, &data, event.source);
            if recovery::is_write_like(&data) {
                armed = recovery::mark_edit_write(&mut state, &token);
            }
        } else if event.event_type == HookEventType::PostToolBatch {
            recovery::close_batch(&mut state);
        } else if turn_start {
            mcp_calls.extend(recovery::turn_start(&mut state));
        }

        // core.py:697-702.
        let mut facts = eval_context::facts(&context);
        facts.extend(ownership);
        facts.extend(review);
        // core.py:296-304, blocked_tool_recovery.py:269-294: the retry_limit rules run alone,
        // block effects only, ahead of enforcement. Their block is not an original block, so the
        // recorded one stays (evaluation.py:385); the refused write settles its mark (493).
        if before_tool {
            let gates = pass
                .retry_limit(&rule_events, &data, &state.vars, &facts)
                .await?;
            if !gates.is_empty() {
                if armed {
                    recovery::clear_edit_write(&mut state);
                }
                let tool_name = match recovery::tool_identity(&data) {
                    name if name.is_empty() => "-".to_owned(),
                    name => name,
                };
                let (mut response, result) = response::assemble(
                    HookResponse::default(),
                    Outcome::ZeroMatch,
                    Assembly {
                        decision: recovery::Override::None,
                        gates: &gates,
                        turn_end_event: false,
                        state: &mut state,
                        tool_name: &tool_name,
                        mcp_calls,
                    },
                );
                repeat_reason::finalize(&mut state, None, true, &mut response);
                return Ok(outcome(response, state, result));
            }
        }

        // core.py:539-602: agent enforcement carries the base-merge admission; step follows.
        if before_tool {
            let input = EnforcementInput::new(&context, &data, &state.vars);
            let agent = self
                .enforcement
                .agent(input, context.base_merge_write)
                .await?;
            let denied = match agent {
                Some(denial) => Some(denial),
                None => {
                    let verdict = self.enforcement.step(input, pass.checkout()).await?;
                    state.absorb(verdict.changes);
                    verdict.denial
                }
            };
            if let Some(denial) = denied {
                return Ok(refuse(denial, pass, &data, state, armed));
            }
        }

        let (step_notice, step_processed) = current_step::complete(
            self.active_step.as_deref(),
            &context,
            &data,
            &mut state,
            pass,
        )
        .await?;

        // core.py:622-669 records the override and still runs the rule pass.
        let decision = if before_tool && is_discovery_call(event) {
            recovery::Override::Allow
        } else {
            recovery::stop_override(&mut state, turn_end, subagent_stop, &token)
        };
        if event.event_type == HookEventType::AfterTool {
            recovery::after_tool(&mut state, &data, &event.metadata);
        }

        let target =
            eval_context::project_target_task(&context, pass, &data, &state.vars, None).await?;
        target.write_facts(&mut facts);
        let anchored = dirty_facts::anchored(&context, pass);
        dirty_facts::write(&context, anchored, &data, &state.vars, target, &mut facts);
        stop_analysis::supply(&context, pass, &data, &mut state, &mut facts).await;
        let looked_up = match (pass.stop_analysis_host(), context.session_id) {
            (Some(host), Some(session_id)) => Some(
                stop_wait_facts(host.reads, turn_end, &session_id.to_string(), &state.vars).await,
            ),
            _ => None,
        };
        // core.py:351-354 and :396-399: Python binds the four wait defaults on every pass, and
        // only a turn end with a session looks them up. A bound turn end without the host
        // stays unknown, so a blocking rule that reads them fails closed.
        let defaults = (!turn_end || context.session_id.is_none()).then(StopWaitFacts::default);
        if let Some(stop_wait) = looked_up.as_ref().or(defaults.as_ref()) {
            stop_wait.write_facts(&mut facts);
        }
        unclaimed_work::write_facts(unclaimed, &mut facts);
        if turn_end && let Some(stop_wait) = &looked_up {
            stop_accounting::charge(&mut state, stop_wait.has_durable_stop_wait);
        }
        let first = pass
            .evaluate(&rule_events, &data, &state.vars, &facts, PassMode::Full)
            .await?;
        state.absorb(first.eager_changes);
        state.receipt_variables.extend(first.receipt_variables);
        let mut response = first.response;
        let mut modified_input = response.modified_input.take();
        let mut gates = first.gates;
        // evaluation.py:493-496: a refused write never executes, so it settles its own mark.
        if !gates.is_empty() && armed {
            recovery::clear_edit_write(&mut state);
        }

        if before_tool && gates.is_empty() && !first.proxy_hooks.is_empty() {
            let rewrite = Rewrite {
                context: &context,
                enforcement: self.enforcement.as_ref(),
                proxies: self.proxies.as_ref(),
                triggers: &rule_events,
                facts: &facts,
                target,
                anchored,
            };
            match rewrite
                .run(
                    pass,
                    &mut state,
                    &mut data,
                    &first.proxy_hooks,
                    &mut modified_input,
                )
                .await?
            {
                Recheck::Unchanged => {}
                Recheck::ProxyBlocked(mut denial) => {
                    drop_shown_items(pass);
                    // No gate made the block, so its row takes the proxy stage's name.
                    pass.refused(PROXY_STAGE, &data, &state.vars);
                    let reason = proxy_reason(denial.reason.as_deref());
                    recovery::remember_block(&mut state, &data, Some(PROXY_STAGE), &reason, &[]);
                    denial.reason = Some(reason);
                    response::scrub_block(&mut denial);
                    repeat_reason::finalize(&mut state, Some(PROXY_STAGE), true, &mut denial);
                    return Ok(outcome(*denial, state, Outcome::Block));
                }
                Recheck::EnforcementBlocked(denial) => {
                    drop_shown_items(pass);
                    return Ok(refuse(denial, pass, &data, state, armed));
                }
                Recheck::Replayed(replayed) => {
                    if !replayed.is_empty() && armed {
                        recovery::clear_edit_write(&mut state);
                    }
                    gates = replayed;
                    // The full pass judged the input before this rewrite.
                    response.plan_write = None;
                }
            }
        }

        // core.py:641, 750: late results ride only a finally allowed hook with model context.
        if gates.is_empty()
            && !matches!(decision, recovery::Override::Block(_))
            && context.supports_model_context
            && let Some(port) = pass.inline_mcp()
        {
            for late in port.take_late().await {
                if let Some(name) = &late.call.success_variable {
                    state.set(name, Value::Bool(true));
                    if late.call.delivery == Delivery::OnReceipt {
                        state
                            .receipt_variables
                            .insert(name.clone(), Value::Bool(true));
                    }
                }
                match injected(port, &late.call, &late.result).await {
                    Ok(part) => response.add_context(part, false),
                    // S6: logged without the result; nothing injected.
                    Err(error) => tracing::warn!(
                        "Late mcp_call result {}/{} (rule {}) was not injected: {error}",
                        late.call.server,
                        late.call.tool,
                        late.call.rule_name
                    ),
                }
            }
        }

        // core.py:790-805.
        response.modified_input = modified_input;
        let tool_name = match recovery::tool_identity(&data) {
            name if name.is_empty() => "-".to_owned(),
            name => name,
        };
        let (mut response, result) = response::assemble(
            response,
            first.outcome,
            Assembly {
                decision,
                gates: &gates,
                // evaluation.py:864-866 reads the raw event, not the bypassed triggers.
                turn_end_event: triggers::is_turn_end(event.event_type),
                state: &mut state,
                tool_name: &tool_name,
                mcp_calls,
            },
        );
        if response.decision == HookDecision::Block {
            response.plan_write = None;
        }
        if turn_end {
            state.set(
                "_blocked_turn_end_pending",
                Value::Bool(response.decision == HookDecision::Block),
            );
        }
        // evaluation.py:384-395. A retry-limit escalation is not an original block, so a gate
        // list holding one keeps the recorded block.
        if before_tool
            && response.decision == HookDecision::Block
            && !gates.iter().any(|gate| gate.retry_limit)
        {
            let reason = response.reason.as_deref().unwrap_or_default();
            recovery::remember_block(&mut state, &data, None, reason, &gates);
        }
        // evaluation.py:396-412 on every block exit, after the recovery state keeps the full
        // reason.
        repeat_reason::finalize(&mut state, None, before_tool, &mut response);
        if let (Some(reader), Some(session_id)) = (&self.active_step, context.session_id)
            && current_step::can_deliver_notice(&context)
        {
            pass.defer_step_notice(reader.clone().pending_notices(session_id), step_notice);
        } else if let Some(notice) = step_notice {
            response.add_context([("step_transition".into(), notice)], true);
        }
        let mut outcome = outcome(response, state, result);
        outcome.staged_effects.direct_step_processed =
            step_processed && current_step::direct_after_tool(event);
        Ok(outcome)
    }
}

impl DriverLifecycle for NativeLifecycle {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let session = context.session_id;
            let mut outcome = self.evaluate(context, pass).await?;
            // The shown-item record joins the receipt once, before the driver persists (S1). It
            // belongs to the session the rules ran for; any other is refused, never written (C3).
            if let Some(port) = pass.inline_mcp() {
                let staged = port.take_staged();
                if let Some(bound) = &staged.session_id {
                    let ran_for = session.map(|session| Value::String(session.to_string()));
                    if ran_for.as_ref() != Some(bound) {
                        return Err(DriverError::SessionBindingRefused);
                    }
                    outcome.staged_effects = outcome.staged_effects.merge(&staged);
                }
            }
            Ok(outcome)
        })
    }

    fn enforces_tools(&self) -> bool {
        true
    }

    fn tdd_skill(&self) -> Option<String> {
        self.observers.tdd_skill()
    }
}

/// Only native catalog tools and qualified Gobby schema/inventory calls survive rule gates.
fn is_discovery_call(event: &HookEvent) -> bool {
    let Some(tool) = event.data.get("tool_name").and_then(Value::as_str) else {
        return false;
    };
    if super::agent_tools::is_provider_discovery(tool) {
        return matches!(
            (event.source, tool),
            (SessionSource::Claude, "ToolSearch") | (SessionSource::Grok, "search_tool")
        );
    }
    let Some(target @ ("get_tool_schema" | "list_tools")) = gobby_proxy_suffix(tool) else {
        return false;
    };
    match event.source {
        SessionSource::Claude | SessionSource::Codex | SessionSource::Droid => true,
        // Grok's ACP adapter records the selected tool's original name before qualifying
        // bare aliases. Require the same qualified target at both stages.
        SessionSource::Grok => event
            .metadata
            .get("original_tool_name")
            .and_then(Value::as_str)
            .and_then(gobby_proxy_suffix)
            .is_some_and(|original| original == target),
        SessionSource::Agy
        | SessionSource::Git
        | SessionSource::Pipeline
        | SessionSource::Unknown => false,
    }
}

/// End the event on an agent or step refusal. `state` already holds the step check's writes, so
/// the runner hears the step that the audit row names (evaluation.py:377). Every refusal is a
/// BeforeTool block, so it records the recovery state.
fn refuse(
    denial: EnforcementDenial,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    mut state: State,
    armed: bool,
) -> DriverOutcome {
    if armed {
        recovery::clear_edit_write(&mut state);
    }
    pass.refused(denial.rule_name, data, &state.vars);
    recovery::remember_block(
        &mut state,
        data,
        Some(denial.rule_name),
        &denial.reason,
        &[],
    );
    let rule_name = denial.rule_name;
    let mut response = denial.into_response();
    repeat_reason::finalize(&mut state, Some(rule_name), true, &mut response);
    outcome(response, state, Outcome::Block)
}

/// A block that answers without the first pass's context drops the record of what that context
/// showed, so the items show again on the next hook (S1).
fn drop_shown_items(pass: &dyn PassRunner) {
    if let Some(port) = pass.inline_mcp() {
        port.take_staged();
    }
}

/// `ensure_block_reason` (blocked_tool_recovery.py:146-170) for the proxy-hook block
/// (core.py:722-729): the reason stripped as Python's `str.strip` does, which also strips
/// U+001C..U+001F, or the stage's fallback when nothing is left (evaluation.py:315-323).
fn proxy_reason(reason: Option<&str>) -> String {
    let cleaned = reason
        .unwrap_or_default()
        .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    if !cleaned.is_empty() {
        return cleaned.to_owned();
    }
    tracing::warn!("proxy-hook block response omitted its reason; using the stage fallback");
    format!(
        "{GATE_HEADER}[{PROXY_STAGE}]\nGobby blocked this event without providing a reason. This is a bug."
    )
}

fn outcome(response: HookResponse, mut state: State, outcome: Outcome) -> DriverOutcome {
    state
        .eager
        .retain(|key, value| state.step_baseline.get(key) != Some(value));
    let staged_effects = if state.receipt_variables.is_empty() {
        Default::default()
    } else {
        super::receipt_effects::StagedEffects {
            session_id: Some(serde_json::json!(state.session_id)),
            session_variables: Some(Value::Object(state.receipt_variables)),
            ..Default::default()
        }
    };
    DriverOutcome {
        response,
        eager_changes: state.eager,
        staged_effects,
        outcome,
        audit_records: Vec::new(),
        observed_claim_task_id: state.observed_claim,
    }
}
