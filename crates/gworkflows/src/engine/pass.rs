//! The rule pass driver (`_run_rule_loop_pass` and `_assemble_response`): selection, rule and
//! effect conditions, block gates, effect application and the assembled response.
//!
//! The caller supplies the verified project, tool classes, checkout reads and helper host.

use std::time::Instant;

use serde_json::{Map, Value as Json, json};
use uuid::Uuid;

use crate::condition::helpers::{
    self, CHECKOUT_WRITE_PATHS_MATCH,
    assistant_response::assistant_response_text,
    sessions::{HelperQueries, Reads},
};
use crate::condition::regex_specs::NativeCompiler;
use crate::condition::rule_queries::TaskQueries;
use crate::condition::value::{Value, truthy};
use crate::condition::{Args, ConditionError, HelperError, HelperFuture, Scope};
use crate::definitions::{Delivery, EffectType, RuleEffect, RuleTriggerEvent, ToolScope};
use crate::event::{ContextPart, HookDecision, HookEventType, HookResponse};
use crate::matching::selectors::Selection;
use crate::normalize::{normalize_tool_fields, rule_tool_input_error};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use crate::templates::RenderError;

use super::PassError;
use super::agent_tools::is_reserved;
use super::compiled::{
    CompiledCondition, CompiledEffect, CompiledLoad, CompiledRule, CompiledRuleSource,
    CompiledRules,
};
use super::mcp_injection_cache::InlineMcp;
use super::selection::{effect_matches_event, selected};
use super::tool_class::ToolClassPolicy;
use context::{context_map, named, rule_input};

#[path = "pass/config_patch.rs"]
pub(super) mod config_patch;

#[cfg(test)]
#[path = "pass/mcp_conditions_tests.rs"]
mod mcp_conditions_tests;

#[cfg(test)]
#[path = "pass/navigation_conditions_tests.rs"]
mod navigation_conditions_tests;

#[cfg(test)]
#[path = "pass/tool_outcomes_tests.rs"]
mod tool_outcomes_tests;

#[cfg(test)]
#[path = "pass/wait_facts_tests.rs"]
mod wait_facts_tests;

#[path = "pass/context.rs"]
mod context;

pub mod tool_scope;

const OMITTED_REASON: &str = "Rule block effect omitted a reason. Update the rule definition to explain why the event was blocked.";
const GATE_SEPARATOR: &str = "\n\n";
pub(super) const GATE_HEADER: &str = "Rule enforced by Gobby: ";

mod host;
pub use host::{CheckoutHelpers, HelperContext, HelperHost};

const OUTSTANDING_MONOLITH_PATHS: &str = "outstanding_monolith_paths";
const PROJECTED_MONOLITH_PATHS: &str = "projected_monolith_paths";

/// Whether a helper needs the delivery's checkout reads.
pub(super) fn is_checkout_helper(name: &str) -> bool {
    matches!(
        name,
        CHECKOUT_WRITE_PATHS_MATCH
            | NAVIGATION_REQUIRES_INDEX
            | OUTSTANDING_MONOLITH_PATHS
            | PROJECTED_MONOLITH_PATHS
    )
}

impl<B: NodeCheckoutBackend + Send> CheckoutHelpers for CheckoutReads<'_, B> {
    /// A handler can fill the first argument from text the agent wrote, so that argument supplies
    /// no directory: they are the delivery's.
    fn call(
        &mut self,
        project_id: Option<Uuid>,
        project_path: Option<&str>,
        variables: &Map<String, Json>,
        name: &str,
        mut args: Args,
    ) -> Result<Value, HelperError> {
        if name == OUTSTANDING_MONOLITH_PATHS {
            return helpers::monolith_guard::outstanding_monolith_paths(
                self,
                project_path,
                variables,
                &args,
            );
        }
        if name == PROJECTED_MONOLITH_PATHS {
            return helpers::monolith_guard::projected_monolith_paths(
                self,
                project_path,
                Ok(None),
                None,
                &args,
            );
        }
        let matches_paths = name == CHECKOUT_WRITE_PATHS_MATCH;
        let parameter = if matches_paths { "event_data" } else { "data" };
        let given = args.positional.first_mut().or_else(|| {
            args.keywords
                .iter_mut()
                .find_map(|(keyword, value)| (**keyword == *parameter).then_some(value))
        });
        match given {
            Some(Value::Dict(data)) => {
                let cwd = self
                    .delivery_cwd()
                    .map_or(Value::None, |cwd| Value::Str(cwd.into()));
                for (key, value) in [
                    ("cwd", cwd),
                    ("project_path", Value::None),
                    ("tool_input", Value::None),
                ] {
                    data.insert(Value::Str(key.into()), value)
                        .map_err(|_| HelperError::Exception)?;
                }
            }
            // `event_data or {}`: only an empty value stands for an empty dict.
            Some(data) if matches_paths && truthy(data) => return Err(HelperError::Exception),
            _ => {}
        }
        match name {
            CHECKOUT_WRITE_PATHS_MATCH => {
                helpers::call_checkout_write_paths_match(self, project_id, None, &args)
            }
            NAVIGATION_REQUIRES_INDEX => {
                helpers::navigation::navigation_requires_index(self, variables, &args)
            }
            _ => Err(HelperError::Exception),
        }
    }
}

/// One event's verified inputs.
pub struct PassInput<'a> {
    /// The resolved trigger list; one pass runs over the union of their rules
    /// (rule_selection.py:28-64).
    pub triggers: &'a [RuleTriggerEvent],
    /// The hook's own event type, which rules read as `event.event_type` (evaluation.py:580).
    pub event_type: &'a str,
    /// The project the caller verified; never read from the payload.
    pub project_id: Option<Uuid>,
    /// The checkout path the caller verified, if any; never read from a rule variable.
    pub project_path: Option<&'a str>,
    pub data: &'a Map<String, Json>,
    pub metadata: &'a Map<String, Json>,
    pub variables: &'a Map<String, Json>,
    pub is_spawned_agent: bool,
    /// The session's resolved, enabled agent definition selection, as the caller resolved it;
    /// `None` when no definition resolved.
    pub agent: Option<&'a Selection<'a>>,
    pub tool_classes: &'a ToolClassPolicy,
    pub host: &'a dyn HelperHost,
    /// Verified per-hook path authorities supplied by the caller.
    pub path_host: Option<&'a helpers::paths::PathHost>,
    /// Whether the provider runs a rewritten input, as normalization needs to know.
    pub can_rewrite_input: bool,
}

/// How the pass ended, by precedence: Block, then Mutating, then MatchedAllow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    ZeroMatch,
    MatchedAllow,
    Mutating,
    Block,
}

/// A proxy hook the pass deferred until every original-input denial passed
/// (evaluation.py:79,734).
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredProxyHook {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub effect: RuleEffect,
}

/// One rendered denial with its delivery metadata (evaluation.py:95-105).
#[derive(Debug, Clone, PartialEq)]
pub struct BlockGate {
    pub rule_name: String,
    pub reason: String,
    /// The rule `when` combined with the effect `when`, as the block audit row records it
    /// (block_audit.py:25-31; evaluation.py:95-105): the effect condition when the rule has
    /// none or the two are equal, the rule condition when the effect has none, otherwise
    /// `{"rule": ..., "effect": ...}`.
    pub condition: Option<Json>,
    pub acknowledge_variable: Option<String>,
    pub delivery: Delivery,
    pub recovery_when: Option<String>,
    /// Whether a `retry_limit` rule made this gate. Its escalation is not an original block,
    /// so it leaves the recorded recovery state alone (evaluation.py:385).
    pub retry_limit: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassOutcome {
    pub outcome: Outcome,
    pub response: HookResponse,
    /// Rules that applied an effect or blocked, in evaluation order.
    pub matched: Vec<Uuid>,
    /// Final pass-local values, including writes held for receipt delivery.
    pub eager_changes: Map<String, Json>,
    /// Values explicitly staged by `set_variable` for acknowledgement of this receipt.
    pub receipt_variables: Map<String, Json>,
    pub audit_order: Vec<Uuid>,
    /// Proxy hooks deferred until the original input's denials pass, in rule order.
    pub proxy_hooks: Vec<DeferredProxyHook>,
    /// The rendered denials with their delivery metadata, in gate order.
    pub gates: Vec<BlockGate>,
    pub tool_scope: Option<ToolScope>,
}

pub(super) struct AllowEvaluation {
    pub(super) rule_name: String,
    pub(super) latency_ms: f64,
}

#[derive(Default)]
pub(super) struct PassObservations {
    pub(super) allows: Vec<AllowEvaluation>,
    pub(super) suppressions: Vec<SuppressedTurnEnd>,
}

pub(super) struct SuppressedTurnEnd {
    pub(super) rule_name: &'static str,
    pub(super) cause: &'static str,
    pub(super) gate_count: usize,
    pub(super) blocked_rules: Vec<String>,
    pub(super) step: Option<String>,
}

// evaluation.py:546-555 uses the raw hook kind and the initial trusted session variables.
fn turn_end_suppression(input: &PassInput<'_>) -> Option<(&'static str, &'static str)> {
    if !matches!(
        HookEventType::from_wire(input.event_type),
        Some(HookEventType::Stop | HookEventType::AfterAgent | HookEventType::StopFailure)
    ) {
        return None;
    }
    if input.variables.get("_handoff_turn_end_pending") == Some(&Json::Bool(true)) {
        Some(("pending-handoff-delivery", "pending handoff delivery"))
    } else if input.variables.get("turn_interrupt_initiated") == Some(&Json::Bool(true)) {
        Some(("interrupt-initiated-turn", "interrupt-initiated turn"))
    } else {
        None
    }
}

/// Which effects one rule loop runs. The post-rewrite replay runs block effects only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassMode {
    Full,
    BlockEffectsOnly,
    /// The before-tool retry-limit lane (core.py:296-304): the retry_limit rules alone, block
    /// effects only.
    RetryLimit,
}

/// How far one rule loop goes.
pub(super) struct LoopScope<'q, 't> {
    pub(super) mode: PassMode,
    /// When false, the first blocking rule ends the loop.
    pub(super) aggregate_blocks: bool,
    pub(super) session_queries: Option<&'q mut (dyn HelperQueries + Send + 'q)>,
    pub(super) task_queries: Option<&'t mut (dyn TaskQueries + Send + 't)>,
}

/// The compiled-rule cache and the pass over it.
pub struct PassDriver {
    rules: CompiledRules,
}

impl PassDriver {
    pub fn new(rules: CompiledRules) -> Self {
        Self { rules }
    }

    pub async fn load<S: CompiledRuleSource>(
        &self,
        source: &S,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<CompiledLoad, PassError> {
        self.rules.load(source, triggers, project_id).await
    }

    /// Run the pass. The event data is first normalized with the caller's checkout reads, so
    /// provider field names (`function_name`, `toolArgs`, ...) reach rules as their canonical
    /// fields; a normalization failure fails the pass closed.
    pub async fn evaluate<S: CompiledRuleSource, B: NodeCheckoutBackend + Send>(
        &self,
        source: &S,
        input: &PassInput<'_>,
        reads: &mut CheckoutReads<'_, B>,
        session_queries: Option<&mut (dyn HelperQueries + Send)>,
        task_queries: Option<&mut (dyn TaskQueries + Send)>,
    ) -> Result<PassOutcome, PassError> {
        let mut data = input.data.clone();
        normalize_tool_fields(reads, &mut data, input.can_rewrite_input)
            .map_err(|_| PassError::InputUnavailable)?;
        let input = &PassInput {
            data: &data,
            ..*input
        };
        let scope = LoopScope {
            mode: PassMode::Full,
            aggregate_blocks: true,
            session_queries,
            task_queries,
        };
        self.evaluate_normalized(source, input, &Map::new(), reads, scope, None)
            .await
    }

    /// `facts` answer bare names ahead of the variables, the writes of earlier rules included.
    pub(super) async fn evaluate_normalized<
        S: CompiledRuleSource,
        B: NodeCheckoutBackend + Send,
    >(
        &self,
        source: &S,
        input: &PassInput<'_>,
        facts: &Map<String, Json>,
        reads: &mut CheckoutReads<'_, B>,
        scope: LoopScope<'_, '_>,
        mut observations: Option<&mut PassObservations>,
    ) -> Result<PassOutcome, PassError> {
        let suppression = turn_end_suppression(input);
        let load = self.load(source, input.triggers, input.project_id).await?;
        let mut run = Run {
            rules: &self.rules,
            input,
            facts,
            reads,
            session_queries: scope.session_queries,
            task_queries: scope.task_queries,
            mode: scope.mode,
            variables: input.variables.clone(),
            eager_changes: Map::new(),
            receipt_variables: Map::new(),
            response: HookResponse::default(),
            context: Vec::new(),
            proxy_hooks: Vec::new(),
            tool_scope: None,
            inline_blocks: Vec::new(),
        };
        let mut gates = Vec::new();
        let mut matched = Vec::new();
        let mut blocked_rules = Vec::new();
        let lane = scope.mode == PassMode::RetryLimit;
        // core.py:296-304: retry_limit rules run only in their own lane, never in the full pass
        // or its replay (core.py:783 replays the filtered rules).
        for rule in load
            .rules
            .iter()
            .filter(|rule| rule.body.retry_limit == lane)
        {
            let previous_gates = gates.len();
            let allows = observations
                .as_mut()
                .map(|observations| &mut observations.allows);
            if run
                .rule_applies(rule, &mut gates, suppression.is_some(), allows)
                .await?
            {
                matched.push(rule.id);
            }
            // evaluation.py:831-835.
            if !scope.aggregate_blocks && suppression.is_none() && !gates.is_empty() {
                break;
            }
            if suppression.is_some() && observations.is_some() && gates.len() > previous_gates {
                blocked_rules.push(rule.name.clone());
            }
        }
        if let Some((rule_name, cause)) = suppression
            && !gates.is_empty()
        {
            if let Some(observations) = observations {
                observations.suppressions.push(SuppressedTurnEnd {
                    rule_name,
                    cause,
                    gate_count: gates.len(),
                    blocked_rules,
                    step: run
                        .variables
                        .get("current_step")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                });
            }
            gates.clear();
        }
        Ok(run.finish(gates, matched))
    }
}

pub(super) struct Run<'p, 'q, 't, 'i, 'c, B: NodeCheckoutBackend> {
    rules: &'p CompiledRules,
    input: &'p PassInput<'i>,
    facts: &'p Map<String, Json>,
    reads: &'p mut CheckoutReads<'c, B>,
    session_queries: Option<&'p mut (dyn HelperQueries + Send + 'q)>,
    task_queries: Option<&'p mut (dyn TaskQueries + Send + 't)>,
    mode: PassMode,
    pub(super) variables: Map<String, Json>,
    pub(super) eager_changes: Map<String, Json>,
    pub(super) receipt_variables: Map<String, Json>,
    pub(super) response: HookResponse,
    pub(super) context: Vec<ContextPart>,
    pub(super) proxy_hooks: Vec<DeferredProxyHook>,
    pub(super) tool_scope: Option<ToolScope>,
    /// Block reasons from inline `mcp_call` outcomes, made gates by the rule loop.
    pub(super) inline_blocks: Vec<String>,
}

impl<'p, 'q, 't, 'i, 'c, B: NodeCheckoutBackend + Send> Run<'p, 'q, 't, 'i, 'c, B> {
    /// One rule through the loop; true when it applied an effect or blocked.
    async fn rule_applies(
        &mut self,
        rule: &CompiledRule,
        gates: &mut Vec<BlockGate>,
        suppress_turn_end_blocks: bool,
        allow_evaluations: Option<&mut Vec<AllowEvaluation>>,
    ) -> Result<bool, PassError> {
        let data = self.input.data;
        if !selected(
            rule,
            data,
            &self.variables,
            self.input.is_spawned_agent,
            self.input.agent,
        ) || !rule
            .effects
            .iter()
            .any(|effect| effect_matches_event(effect, data))
        {
            return Ok(false);
        }
        let fail_closed = rule.effects.iter().any(is_block);
        if !self.condition(rule.when.as_ref(), fail_closed).await? {
            return Ok(false);
        }
        // The replay and the retry-limit lane run block effects only.
        let replay = self.mode != PassMode::Full;
        if replay || (!suppress_turn_end_blocks && !gates.is_empty()) {
            for effect in rule.effects.iter().filter(|effect| is_block(effect)) {
                if effect_matches_event(effect, data)
                    && self.condition(effect.when.as_ref(), true).await?
                {
                    // The replay keeps effect metadata. A later inline gate in a full pass
                    // carries no delivery metadata (evaluation.py:778-783).
                    gates.push(self.gate(rule, effect, replay).await?);
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let started = allow_evaluations.as_ref().map(|_| Instant::now());
        let mut applied = false;
        let mut deferred = None;
        for effect in &rule.effects {
            if !effect_matches_event(effect, data) {
                continue;
            }
            let block = is_block(effect);
            if !self.condition(effect.when.as_ref(), block).await? {
                continue;
            }
            if block {
                if deferred.is_none() {
                    deferred = Some(effect);
                }
            } else {
                applied |= self.apply(rule, effect).await?;
                // evaluation.py:568-576: an inline outcome may block; later effects still apply.
                for reason in std::mem::take(&mut self.inline_blocks) {
                    gates.push(BlockGate {
                        rule_name: rule.name.clone(),
                        reason,
                        condition: combined_condition(
                            rule.body.when.as_deref(),
                            effect.effect.when.as_deref(),
                        ),
                        acknowledge_variable: None,
                        delivery: Delivery::Eager,
                        recovery_when: None,
                        retry_limit: rule.body.retry_limit,
                    });
                }
            }
        }
        if let Some(effect) = deferred {
            gates.push(self.gate(rule, effect, true).await?);
            applied = true;
        } else if let Some((evaluations, started)) = allow_evaluations.zip(started) {
            // Telemetry records evaluated rules even when all effect conditions miss.
            evaluations.push(AllowEvaluation {
                rule_name: rule.name.clone(),
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }
        Ok(applied)
    }

    fn finish(mut self, gates: Vec<BlockGate>, matched: Vec<Uuid>) -> PassOutcome {
        let context = std::mem::take(&mut self.context);
        self.response.add_context(context, false);
        let outcome = if !gates.is_empty() {
            self.response.decision = HookDecision::Block;
            // The lifecycle renders the aggregate from `gates`; each gate keeps its own text here.
            self.response.reason = Some(
                gates
                    .iter()
                    .map(|gate| format!("{GATE_HEADER}[{}]\n{}", gate.rule_name, gate.reason))
                    .collect::<Vec<_>>()
                    .join(GATE_SEPARATOR),
            );
            Outcome::Block
        } else if self.response.modified_input.is_some() {
            Outcome::Mutating
        } else if !matched.is_empty() {
            Outcome::MatchedAllow
        } else {
            Outcome::ZeroMatch
        };
        let tool_scope = if gates.is_empty() {
            self.tool_scope
        } else {
            None
        };
        PassOutcome {
            outcome,
            response: self.response,
            audit_order: matched.clone(),
            matched,
            eager_changes: self.eager_changes,
            receipt_variables: self.receipt_variables,
            proxy_hooks: self.proxy_hooks,
            gates,
            tool_scope,
        }
    }

    /// One rendered denial (evaluation.py:676-684, 778-783, 799-807). `delivery` carries the
    /// effect's acknowledgement, delivery and recovery metadata; a later inline gate has none.
    async fn gate(
        &mut self,
        rule: &CompiledRule,
        effect: &CompiledEffect,
        delivery: bool,
    ) -> Result<BlockGate, PassError> {
        let mut reason = match &effect.effect.reason {
            Some(reason) => self.render(reason).await?,
            None => OMITTED_REASON.to_owned(),
        };
        if let Some(refusal) = &rule.refused {
            reason.push_str(&format!(
                "\nThis rule's configuration was refused at load ({refusal}), so it fails closed."
            ));
        }
        let metadata = &effect.effect;
        Ok(BlockGate {
            rule_name: rule.name.clone(),
            reason,
            condition: combined_condition(rule.body.when.as_deref(), metadata.when.as_deref()),
            acknowledge_variable: metadata
                .acknowledge_variable
                .as_ref()
                .filter(|name| !name.is_empty())
                .filter(|name| delivery && (!is_reserved(name) || rule.is_internal()))
                .cloned(),
            delivery: if delivery {
                metadata.delivery
            } else {
                Delivery::Eager
            },
            recovery_when: delivery.then(|| metadata.recovery_when.clone()).flatten(),
            retry_limit: rule.body.retry_limit,
        })
    }

    /// A rule or effect condition. An absent condition holds; a failed one holds only when
    /// `fail_closed`; a deadline or cancellation ends the pass.
    pub(super) async fn condition(
        &mut self,
        condition: Option<&CompiledCondition>,
        fail_closed: bool,
    ) -> Result<bool, PassError> {
        let Some(condition) = condition else {
            return Ok(true);
        };
        let Ok(condition) = condition else {
            return Ok(fail_closed);
        };
        match self.evaluate(condition).await {
            Ok(value) => Ok(truthy(&value)),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(PassError::DeadlineExceeded)
            }
            Err(ConditionError::Deterministic(_)) => Ok(fail_closed),
        }
    }

    /// Evaluate an expression the pass compiles at run time (`set_variable` values).
    pub(super) async fn expression(&mut self, source: &str) -> Result<Option<Json>, PassError> {
        let Ok(condition) = self.rules.compile_condition(source) else {
            return Ok(None);
        };
        match self.evaluate(&condition).await {
            Ok(value) => Ok(Some(value.to_json())),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(PassError::DeadlineExceeded)
            }
            Err(ConditionError::Deterministic(_)) => Ok(None),
        }
    }

    async fn evaluate(
        &mut self,
        condition: &crate::condition::Condition,
    ) -> Result<Value, ConditionError> {
        condition.evaluate(&mut self.scope()).await
    }

    fn scope(&mut self) -> PassScope<'_, 'q, 't, 'i, 'c, B> {
        PassScope {
            input: self.input,
            facts: self.facts,
            variables: &self.variables,
            reads: self.reads,
            session_queries: self.session_queries.as_deref_mut(),
            task_queries: self.task_queries.as_deref_mut(),
        }
    }

    /// The host's inline MCP port. Only a full pass applies non-block effects, so the
    /// block-only replay never reaches it.
    pub(super) fn inline_port(&self) -> Option<&'i dyn InlineMcp> {
        self.input.host.inline_mcp()
    }

    /// Render a rule template; text without template syntax is returned as is. A render
    /// failure other than a deadline yields the source text, as the rule environment does.
    pub(super) async fn render(&mut self, source: &str) -> Result<String, PassError> {
        if !source.contains("{{") && !source.contains("{%") {
            return Ok(source.to_owned());
        }
        let context = context_map(self.input, self.facts, &self.variables);
        let templates = self.rules.shared_templates();
        match templates
            .render_rule_with_scope(
                source,
                context,
                rule_tool_input_error(self.input.data),
                &mut self.scope(),
            )
            .await
        {
            Ok(text) => Ok(text),
            Err(RenderError::DeadlineExceeded) => Err(PassError::DeadlineExceeded),
            Err(_) => Ok(source.to_owned()),
        }
    }

    pub(super) fn data(&self) -> &Map<String, Json> {
        self.input.data
    }

    pub(super) fn input(&self) -> &'p PassInput<'i> {
        self.input
    }

    /// The delivery's checkout is a node's.
    pub(super) fn node_origin(&self) -> bool {
        self.reads.node_origin()
    }

    pub(super) fn reads(&mut self) -> &mut CheckoutReads<'c, B> {
        self.reads
    }
}

fn is_block(effect: &CompiledEffect) -> bool {
    effect.effect.effect_type == EffectType::Block
}

/// `combined_rule_condition` (block_audit.py:25-31).
fn combined_condition(rule: Option<&str>, effect: Option<&str>) -> Option<Json> {
    match (rule, effect) {
        (None, effect) => effect.map(Json::from),
        (Some(rule), Some(effect)) if rule == effect => Some(Json::from(effect)),
        (Some(rule), None) => Some(Json::from(rule)),
        (Some(rule), Some(effect)) => Some(json!({"rule": rule, "effect": effect})),
    }
}

struct PassScope<'s, 'q, 't, 'i, 'c, B: NodeCheckoutBackend> {
    input: &'s PassInput<'i>,
    facts: &'s Map<String, Json>,
    variables: &'s Map<String, Json>,
    reads: &'s mut CheckoutReads<'c, B>,
    session_queries: Option<&'s mut (dyn HelperQueries + Send + 'q)>,
    task_queries: Option<&'s mut (dyn TaskQueries + Send + 't)>,
}

const IS_OPERATOR_TOOL: &str = "is_operator_tool";
const ASSISTANT_RESPONSE_MATCHES_ANY: &str = "assistant_response_matches_any";
pub(super) const SKILL_LOADED: &str = "skill_loaded";
const CONTEXT_INSTRUCTIONS: &str = "context_instructions";
const FIRST_UNLOADED_INSTRUCTION: &str = "first_unloaded_instruction";
const MISSING_CLAIMED_TASK_EXTRA_SKILLS: &str = "missing_claimed_task_extra_skills";
const TIME_IN_WINDOWS: &str = "time_in_windows";
const PATHS_WRITTEN_THIS_TURN: &str = "paths_written_this_turn";
const IS_TOOL_UNLOCKED: &str = "is_tool_unlocked";
const PENDING_SELECTION_FENCE_CALLS: &str = "pending_selection_fence_calls";
const PROJECTED_DEFINITION_PINS: &str = "projected_definition_pins";
const WRAPPED_VALIDATION_COMMAND: &str = "wrapped_validation_command";
const MCP_CALLED: &str = "mcp_called";
const MCP_RESULT_IS_NULL: &str = "mcp_result_is_null";
const MCP_FAILED: &str = "mcp_failed";
const MCP_RESULT_HAS: &str = "mcp_result_has";
const HAS_OPEN_TOOL_ERROR: &str = "has_open_tool_error";
const TOOL_CALL_SUCCEEDED: &str = "tool_call_succeeded";
const TOOL_CALL_FAILED: &str = "tool_call_failed";
const NAVIGATION_REQUIRES_INDEX: &str = "navigation_requires_index";

impl<B: NodeCheckoutBackend + Send> Scope for PassScope<'_, '_, '_, '_, '_, B> {
    fn variable(&self, name: &str) -> Option<Value> {
        let json = named(self.input, self.facts, self.variables, name)?;
        Value::from_json(&json).ok()
    }

    fn has_function(&self, name: &str) -> bool {
        is_checkout_helper(name)
            || helpers::is_path_helper(name)
            || helpers::is_session_helper(name)
            || helpers::is_task_helper(name)
            || helpers::is_workspace_helper(name)
            || has_helper(self.input.host, name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        if name == CHECKOUT_WRITE_PATHS_MATCH && !self.input.host.has_function(name) {
            let result = helpers::call_checkout_write_paths_match(
                self.reads,
                self.input.project_id,
                self.input.project_path,
                &args,
            );
            return Box::pin(async move { result });
        }
        if name == OUTSTANDING_MONOLITH_PATHS {
            let result = CheckoutHelpers::call(
                self.reads,
                self.input.project_id,
                self.input.project_path,
                self.variables,
                name,
                args,
            );
            return Box::pin(async move { result });
        }
        if name == PROJECTED_MONOLITH_PATHS {
            let result = helpers::monolith_guard::projected_monolith_paths(
                self.reads,
                self.input.project_path,
                rule_input(super::selection::rule_tool_input(self.input.data).as_ref()),
                Some(self.input.data),
                &args,
            );
            return Box::pin(async move { result });
        }
        if helpers::is_path_helper(name) {
            let Some(host) = self.input.path_host else {
                return Box::pin(async { Err(HelperError::UnavailableReader) });
            };
            let result =
                helpers::call_path_helper(self.reads, host, &mut NativeCompiler, name, &args)
                    .unwrap_or(Err(HelperError::Exception));
            return Box::pin(async move { result });
        }
        if helpers::is_session_helper(name) {
            let Some(queries) = self.session_queries.as_deref_mut() else {
                return Box::pin(async { Err(HelperError::UnavailableReader) });
            };
            return Box::pin(async move {
                let mut reads = Reads::new(queries);
                helpers::call_session_helper(&mut reads, name, &args)
                    .await
                    .unwrap_or(Err(HelperError::Exception))
            });
        }
        if helpers::is_task_helper(name) {
            let Some(queries) = self.task_queries.as_deref_mut() else {
                return Box::pin(async { Err(HelperError::UnavailableReader) });
            };
            return Box::pin(async move {
                helpers::call_task_helper(queries, name, &args)
                    .await
                    .unwrap_or(Err(HelperError::Exception))
            });
        }
        if helpers::is_workspace_helper(name) {
            let (Some(host), Some(queries)) =
                (self.input.path_host, self.session_queries.as_deref_mut())
            else {
                return Box::pin(async { Err(HelperError::UnavailableReader) });
            };
            let checkout = &mut *self.reads;
            return Box::pin(async move {
                let mut reads = Reads::new(queries);
                helpers::call_workspace_helper(
                    &mut reads,
                    checkout,
                    host,
                    &mut helpers::paths::LocalIdentities,
                    name,
                    &args,
                )
                .await
                .unwrap_or(Err(HelperError::Exception))
            });
        }
        if name == NAVIGATION_REQUIRES_INDEX {
            let result =
                helpers::navigation::navigation_requires_index(self.reads, self.variables, &args);
            return Box::pin(async move { result });
        }
        if name == PROJECTED_DEFINITION_PINS {
            let result = helpers::definition_pins::rule::projected_definition_pins(
                self.reads,
                self.input.project_id,
                rule_input(super::selection::rule_tool_input(self.input.data).as_ref()),
                self.input.data,
                &args,
            );
            return Box::pin(async move { result });
        }
        if name == WRAPPED_VALIDATION_COMMAND {
            let result = helpers::validation_wrapper::with_checkout(
                self.reads,
                self.input.project_id,
                &args,
                |marker| {
                    super::facts::resolve_rule_validation_config(marker)
                        .map_err(|_| HelperError::Exception)
                },
            );
            return Box::pin(async move { result });
        }
        let context = HelperContext {
            variables: self.variables,
            data: self.input.data,
            metadata: self.input.metadata,
            tool_input: super::selection::tool_input(self.input.data),
            project_path: self.input.project_path,
            facts: Some(self.facts),
        };
        call_helper(
            self.input.host,
            self.input.tool_classes,
            context,
            self.input.project_id,
            name,
            args,
        )
    }
}

/// The fact a wait helper answers from (`src/gobby/workflows/engine/templating.py:95-99`).
fn wait_fact(helper: &str) -> Option<&'static str> {
    match helper {
        "has_active_agent_wait" => Some("_has_active_agent_wait"),
        "has_active_coordination_wait" => Some("_has_active_coordination_wait"),
        "has_durable_stop_wait" => Some("_has_durable_stop_wait"),
        _ => None,
    }
}

/// Whether a condition's helper is answered here or by the host.
pub(super) fn has_helper(host: &dyn HelperHost, name: &str) -> bool {
    name == IS_OPERATOR_TOOL
        || name == ASSISTANT_RESPONSE_MATCHES_ANY
        || name == SKILL_LOADED
        || name == CONTEXT_INSTRUCTIONS
        || name == FIRST_UNLOADED_INSTRUCTION
        || name == MISSING_CLAIMED_TASK_EXTRA_SKILLS
        || name == TIME_IN_WINDOWS
        || name == PATHS_WRITTEN_THIS_TURN
        || name == IS_TOOL_UNLOCKED
        || name == PENDING_SELECTION_FENCE_CALLS
        || name == PROJECTED_DEFINITION_PINS
        || name == WRAPPED_VALIDATION_COMMAND
        || name == MCP_CALLED
        || name == MCP_RESULT_IS_NULL
        || name == MCP_FAILED
        || name == MCP_RESULT_HAS
        || name == HAS_OPEN_TOOL_ERROR
        || name == TOOL_CALL_SUCCEEDED
        || name == TOOL_CALL_FAILED
        || wait_fact(name).is_some()
        || host.has_function(name)
}

pub(super) fn call_helper<'a>(
    host: &'a dyn HelperHost,
    tool_classes: &ToolClassPolicy,
    context: HelperContext<'a>,
    project_id: Option<Uuid>,
    name: &'a str,
    args: Args,
) -> HelperFuture<'a> {
    if let Some(fact) = wait_fact(name) {
        let result = helpers::wait_holds(context.facts, fact, &args);
        return Box::pin(async move { result });
    }
    if name == PENDING_SELECTION_FENCE_CALLS {
        return Box::pin(async move {
            use helpers::selection_fence::{
                SelectionTarget, pending_selection_fence_calls, selection_target,
            };
            let target = match selection_target(&args)? {
                SelectionTarget::Unknown => None,
                SelectionTarget::Known(id) => Some(id),
                SelectionTarget::Alias(reference) if project_id.is_some() => {
                    host.task_id(&reference).await?
                }
                SelectionTarget::Alias(_) => None,
            };
            Ok(pending_selection_fence_calls(
                context.variables,
                target.as_deref(),
            ))
        });
    }
    let result = match name {
        IS_OPERATOR_TOOL => tool_classes.call(&args),
        SKILL_LOADED => helpers::skill_loaded(context.variables, &args),
        CONTEXT_INSTRUCTIONS => {
            helpers::instructions::context_instructions(context.variables, &args)
        }
        FIRST_UNLOADED_INSTRUCTION => {
            helpers::instructions::first_unloaded_instruction(context.variables, &args)
        }
        MISSING_CLAIMED_TASK_EXTRA_SKILLS => {
            helpers::instructions::missing_claimed_task_extra_skills(context.variables, &args)
        }
        TIME_IN_WINDOWS => helpers::time_windows::time_in_windows(&args, || host.rule_now()),
        PATHS_WRITTEN_THIS_TURN => {
            helpers::paths::paths_written_this_turn(context.variables, &args)
        }
        IS_TOOL_UNLOCKED => helpers::is_tool_unlocked(context.variables, &args),
        PROJECTED_DEFINITION_PINS => helpers::definition_pins::rule::without_project(&args),
        WRAPPED_VALIDATION_COMMAND => helpers::validation_wrapper::without_checkout(&args),
        MCP_CALLED => helpers::mcp_conditions::mcp_called(context.variables, &args),
        MCP_RESULT_IS_NULL => helpers::mcp_conditions::mcp_result_is_null(context.variables, &args),
        MCP_FAILED => helpers::mcp_conditions::mcp_failed(context.variables, &args),
        MCP_RESULT_HAS => helpers::mcp_conditions::mcp_result_has(context.variables, &args),
        HAS_OPEN_TOOL_ERROR => {
            helpers::tool_outcomes::has_open_tool_error(context.variables, &args)
        }
        TOOL_CALL_SUCCEEDED | TOOL_CALL_FAILED => helpers::tool_outcomes::tool_call_matches(
            context.data,
            context.metadata,
            &args,
            name == TOOL_CALL_SUCCEEDED,
        ),
        ASSISTANT_RESPONSE_MATCHES_ANY => {
            let text = assistant_response_text(
                &Json::Object(context.data.clone()),
                &Json::Object(context.variables.clone()),
            );
            helpers::assistant_response_matches_any(&text, &args)
        }
        _ => return host.call(context, name, args),
    };
    Box::pin(async move { result })
}
