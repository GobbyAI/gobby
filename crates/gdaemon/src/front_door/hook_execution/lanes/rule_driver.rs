//! The door's rule driver: the bound rule pass, with the door's own refusals around it.

use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_sessions::execution_chain::{FUNCTIONS_EXEC_NAMES, validate_functions_exec_wrapper};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::super::failed_pass;
use super::Lanes;
use crate::hook_handlers::tool::shell_cwd_refusal;

/// One delivery's rule driver, over the rule pass bound to it.
pub struct DoorRuleDriver<'a> {
    lanes: &'a Lanes,
    inner: &'a dyn RuleDriver,
    rows: &'a HookRows<'a>,
}

impl Lanes {
    /// The rule driver one delivery dispatches through, over its bound pass and its rows.
    /// `_agent` is the delivery's verified agent; until it is compared with the bound row, every
    /// binding keeps `agent_matches` false.
    pub fn rule_driver<'a>(
        &'a self,
        inner: &'a dyn RuleDriver,
        rows: &'a HookRows<'a>,
        _agent: Option<&'a AgentClaims>,
    ) -> DoorRuleDriver<'a> {
        DoorRuleDriver {
            lanes: self,
            inner,
            rows,
        }
    }
}

impl DoorRuleDriver<'_> {
    /// Whether this hook skips its rule pass (rule_evaluator.py:132). A tool decision never
    /// does, whatever the bypass would answer.
    async fn bypassed(&self, event: &HookEvent, session_id: Option<Uuid>) -> bool {
        if matches!(
            event.event_type,
            HookEventType::BeforeTool | HookEventType::PermissionRequest
        ) {
            return false;
        }
        let session = match session_id {
            None => None,
            Some(id) => self.rows.get(id).await.unwrap_or_else(|error| {
                tracing::warn!(target: "gobby.hooks", %error, "rule bypass session read failed");
                None
            }),
        };
        self.lanes
            .rule_bypass()
            .bypass(event, session.as_ref())
            .await
    }
}

impl RuleDriver for DoorRuleDriver<'_> {
    /// The rule pass unless the hook bypasses it, then the door's own refusals of a tool call
    /// the pass allowed.
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let DriverInput {
                event,
                supports_model_context,
                session_id,
                session_binding,
                project,
                checkout_origin,
                tool_classes,
                deadline,
                admission,
                ownership,
                session_queries,
            } = input;
            let mut outcome = if self.bypassed(event, session_id).await {
                decided(HookResponse::default())
            } else {
                let evaluated = self
                    .inner
                    .evaluate(DriverInput {
                        event: &mut *event,
                        supports_model_context,
                        session_id,
                        session_binding,
                        project,
                        checkout_origin,
                        tool_classes,
                        deadline,
                        admission,
                        ownership,
                        session_queries: session_queries
                            .map(|queries| queries as &mut (dyn HelperQueries + Send)),
                    })
                    .await;
                match evaluated {
                    Ok(outcome) => outcome,
                    // `failed_pass` fails only to have a timeout retried.
                    Err(error) => decided(
                        failed_pass(&self.lanes.handles.pool, event, session_id, error)
                            .await
                            .map_err(|_| DriverError::DeadlineExceeded)?,
                    ),
                }
            };
            if outcome.response.decision == HookDecision::Allow
                && let Some(reason) = refusal(event, checkout_origin)
            {
                outcome.response.decision = HookDecision::Block;
                outcome.response.reason = Some(reason);
                outcome.outcome = Outcome::Block;
            }
            Ok(outcome)
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.inner.outcome_snapshot()
    }
}

/// An outcome no rule produced.
fn decided(response: HookResponse) -> DriverOutcome {
    let outcome = if response.decision == HookDecision::Allow {
        Outcome::ZeroMatch
    } else {
        Outcome::Block
    };
    DriverOutcome {
        response,
        eager_changes: Map::new(),
        staged_effects: StagedEffects::default(),
        outcome,
        audit_records: Vec::new(),
        observed_claim_task_id: None,
    }
}

/// Why the door refuses a tool call its rules allowed (_tool.py:64-85 and :100-110): a shell
/// whose working directory is unproven and which may write, then a Codex wrapper that is not
/// one literal command.
fn refusal(event: &HookEvent, origin: EpochScope) -> Option<String> {
    if event.event_type != HookEventType::BeforeTool {
        return None;
    }
    let proved = |key: &str| event.metadata.get(key) == Some(&Value::Bool(true));
    if proved("_native_shell_cwd_unproven") && !proved("_native_shell_read_only") {
        let detail = event
            .metadata
            .get("_native_shell_cwd_refusal")
            .and_then(Value::as_str);
        return shell_cwd_refusal(matches!(origin, EpochScope::Remote(_)), detail).reason;
    }
    let tool = event.data.get("tool_name").and_then(Value::as_str)?;
    let native = event
        .metadata
        .get("_native_hook_type")
        .and_then(Value::as_str);
    if event.source != SessionSource::Codex
        || !FUNCTIONS_EXEC_NAMES.contains(&tool)
        || native == Some("PreToolUse")
    {
        return None;
    }
    event
        .data
        .get("arguments")
        .or_else(|| event.data.get("tool_input"))
        .and_then(validate_functions_exec_wrapper)
}
