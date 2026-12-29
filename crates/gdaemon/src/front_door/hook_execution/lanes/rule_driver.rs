//! The door's rule driver: the bound rule pass, unless the hook bypasses it.

use std::time::{Duration, Instant};

use gobby_core::admission::AgentClaims;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_sessions::hook_rows::HookRows;

use super::inline_mcp::{INLINE_CALLER, InlineCaller};
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::rule_queries::TaskQueries;
use gobby_workflows::engine::driver::{
    BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
    SessionBinding,
};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use serde_json::Map;
use uuid::Uuid;

use super::super::{Held, failed_pass};
use super::Lanes;
use super::queued_calls::QueuedPass;

/// One delivery's rule driver, over the rule pass bound to it. It owns the time the delivery's
/// blocking effects share.
pub struct DoorRuleDriver<'a> {
    lanes: &'a Lanes,
    inner: &'a dyn RuleDriver,
    rows: &'a HookRows<'a>,
    agent: Option<&'a AgentClaims>,
    matches_no_row: bool,
    budget: BlockingBudget,
}

/// The webhook lane for one delivery: its blocking endpoints share the delivery's budget.
pub struct BudgetedWebhooks<'a> {
    inner: &'a dyn Webhooks,
    budget: &'a BlockingBudget,
}

impl Webhooks for BudgetedWebhooks<'_> {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        self.inner.blocking(event, self.budget.instant(deadline))
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.inner.dispatch(event, response)
    }

    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        self.inner.close(timeout)
    }
}

impl Lanes {
    /// The rule driver one delivery dispatches through, over its bound pass and its rows. The
    /// delivery's blocking budget starts here, so the door builds it when its pass starts.
    /// `agent` is the delivery's verified agent, compared with the bound row before each pass.
    pub fn rule_driver<'a>(
        &'a self,
        inner: &'a dyn RuleDriver,
        rows: &'a HookRows<'a>,
        agent: Option<&'a AgentClaims>,
    ) -> DoorRuleDriver<'a> {
        DoorRuleDriver {
            lanes: self,
            inner,
            rows,
            agent,
            matches_no_row: false,
            budget: BlockingBudget::starting(Instant::now()),
        }
    }
}

/// Whether the run a verified caller claims, if any, is the one its stored session names. The hook
/// door and the gateway both decide a pass's `agent_matches` with it.
pub(in crate::front_door) fn claimed_run_matches(
    claimed: Option<&str>,
    stored: Option<Uuid>,
) -> bool {
    claimed.is_none_or(|run| stored.is_some() && Uuid::parse_str(run).ok() == stored)
}

impl DoorRuleDriver<'_> {
    /// `none` when the delivery vouches for no row: it is replayed, or it names an agent run that
    /// nobody verified.
    pub fn matching_no_row(mut self, none: bool) -> Self {
        self.matches_no_row = none;
        self
    }

    /// Whether the delivery's verified agent, if any, is the bound row's own. The run is read
    /// from the stored row, and a failed read does not match.
    async fn agent_matches(&self, bound: &SessionBinding) -> bool {
        if self.matches_no_row {
            return false;
        }
        let Some(agent) = self.agent else {
            return true;
        };
        let names = |claim: &str, id: Uuid| Uuid::parse_str(claim).is_ok_and(|claim| claim == id);
        if !(names(&agent.session_id, bound.session_id)
            && names(&agent.project_id, bound.project_id)
            && names(&agent.machine_id, bound.machine_id))
        {
            return false;
        }
        let claimed = agent.agent_run_id.as_deref();
        if claimed.is_none() {
            return true;
        }
        let row = self.rows.get(bound.session_id).await.ok().flatten();
        claimed_run_matches(claimed, row.and_then(|row| row.agent_run_id))
    }

    /// The webhook port the same delivery dispatches through.
    pub fn webhooks(&self) -> BudgetedWebhooks<'_> {
        BudgetedWebhooks {
            inner: &*self.lanes.webhooks.webhooks,
            budget: &self.budget,
        }
    }

    /// Whether this hook skips its rule pass (rule_evaluator.py:132). A tool decision never
    /// does, whatever the bypass would answer, and neither does a bound session whose row
    /// cannot be read: only a hook without a session asks the bypass without one.
    async fn bypassed(&self, event: &HookEvent, session_id: Option<Uuid>) -> bool {
        if matches!(
            event.event_type,
            HookEventType::BeforeTool | HookEventType::PermissionRequest
        ) {
            return false;
        }
        let session = match session_id {
            None => None,
            Some(id) => {
                let Ok(Some(row)) = self.rows.get(id).await else {
                    tracing::warn!(target: "gobby.hooks", "rule bypass session unavailable");
                    return false;
                };
                Some(row)
            }
        };
        self.lanes
            .rule_bypass()
            .bypass(event, session.as_ref())
            .await
    }
}

impl RuleDriver for DoorRuleDriver<'_> {
    /// The rule pass unless the hook bypasses it.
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
                admission: _,
                ownership,
                session_queries,
                task_queries,
            } = input;
            Ok(if self.bypassed(event, session_id).await {
                decided(HookResponse::default())
            } else {
                let session_binding = match session_binding {
                    Some(bound) => Some(SessionBinding {
                        agent_matches: self.agent_matches(&bound).await,
                        ..bound
                    }),
                    None => None,
                };
                let caller = session_binding.clone();
                let evaluated = INLINE_CALLER
                    .scope(
                        InlineCaller::Hook(self.agent.cloned()),
                        self.inner.evaluate_within(
                            DriverInput {
                                event: &mut *event,
                                supports_model_context,
                                session_id,
                                session_binding,
                                project,
                                checkout_origin,
                                tool_classes,
                                deadline,
                                // The seat's slot outlives the rule pass: this seat's next hook
                                // waits for this one's handler too.
                                admission: &mut Held,
                                ownership,
                                session_queries: session_queries
                                    .map(|queries| queries as &mut (dyn HelperQueries + Send)),
                                task_queries: task_queries
                                    .map(|queries| queries as &mut (dyn TaskQueries + Send)),
                            },
                            Some(&self.budget),
                        ),
                    )
                    .await;
                // A pass that failed dispatches nothing; one that ran dispatches its own queue.
                let queue = QueuedPass {
                    pool: &self.lanes.handles.pool,
                    tools: &self.lanes.handles.tools,
                    pass: self.inner.installed_pass(),
                    recovery: &self.lanes.handles.recovery,
                    budget: &self.budget,
                    session_id,
                    binding: caller,
                    project,
                    checkout_origin,
                    deadline,
                };
                let evaluated = match evaluated {
                    Ok(outcome) => {
                        INLINE_CALLER
                            .scope(
                                InlineCaller::of_queue(self.agent),
                                queue.run(event, outcome),
                            )
                            .await
                    }
                    Err(error) => Err(error),
                };
                match evaluated {
                    Ok(outcome) => outcome,
                    // `failed_pass` fails only to have a timeout retried.
                    Err(error) => decided(
                        failed_pass(&self.lanes.handles.pool, event, session_id, deadline, error)
                            .await
                            .map_err(|_| DriverError::DeadlineExceeded)?,
                    ),
                }
            })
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
