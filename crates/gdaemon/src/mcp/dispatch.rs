//! The pre-dispatch policy seam. The gateway awaits `PreDispatch::before`
//! exactly once per intercepted Native call, under `deadline()`, after the
//! caller context is seeded and before the tool is dispatched. No production
//! implementation is bound yet; the preflight client is the intended one.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pending_tool_context::{ContextScope, PendingToolContexts};
use gobby_workflows::definitions::ToolScope;
use gobby_workflows::engine::pass::PassDriver;
use gobby_workflows::evidence::tool_errors::{OpenToolErrorIdentity, gateway_identity};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::authority::{AuthorizedScope, EffectAuthority};
use super::completion::CompletionInput;
use super::in_process::VerifiedScopeCaller;
use super::session::OwnerKey;
use crate::front_door::hook_runtime::pre_dispatch_failure::{FailureAttempt, FailureWriter};

mod installed_scope;

/// The caller context seeded before the policy pass: the resolved caller
/// session and that session's project, the authority the call carries, and the
/// cells the policy pass fills once for this call.
#[derive(Debug, Clone)]
pub struct CallContext {
    pub session_id: String,
    pub project_id: Option<String>,
    /// The call's authority, created from the verified credential; `None` when the
    /// request yielded none.
    pub effect_authority: Option<EffectAuthority>,
    pub(super) worker_fence: Option<gobby_terminals::write_api::Fence>,
    /// The credential and selected session resolved on the native MCP transport.
    pub(crate) operator_after: Option<OperatorAfterCaller>,
    /// The operator's API key or browser login and the session it was admitted to name. The
    /// policy pass may set that session up first; the operator gains nothing else by it.
    pub(crate) operator_setup: Option<OperatorAfterCaller>,
    /// Whether the call is the CLI's own internal call, which the policy pass is told.
    pub cli_internal: bool,
    /// The one instant the policy pass must answer by, set by the dispatcher.
    pub policy_not_after: OnceLock<tokio::time::Instant>,
    pub(super) request_budget: Option<std::sync::Arc<super::request_budget::RequestBudget>>,
    /// The Python worker decision, including its generation and prepared ticket.
    pub policy_stamp: OnceLock<PolicyStamp>,
    native_rewrite_stamp: OnceLock<CanonicalCall>,
    /// The scope an allowing policy pass authorized, set by the policy.
    pub authorized_scope: OnceLock<AuthorizedScope>,
    /// Where completion records the call's gateway step completion, set by an allowing hook
    /// door policy pass whose authority binds the caller's session row.
    direct_completion: OnceLock<DirectCompletionTarget>,
    pub(crate) failure_attempt: OnceLock<Arc<FailureAttempt>>,
    original_failure_identity: OnceLock<OpenToolErrorIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OperatorAfterCaller {
    pub(crate) owner: OwnerKey,
    pub(crate) session: Uuid,
    pub(crate) project: Uuid,
}

/// The provider-context store and verified scope a gateway step completion is recorded in,
/// with the caller's call as its own after-tool will report it.
#[derive(Clone)]
pub(crate) struct DirectCompletionTarget {
    store: Arc<PendingToolContexts>,
    scope: ContextScope,
    data: Map<String, Value>,
}

impl DirectCompletionTarget {
    pub(crate) fn new(
        store: Arc<PendingToolContexts>,
        scope: ContextScope,
        data: Map<String, Value>,
    ) -> Self {
        Self { store, scope, data }
    }

    /// Records the completion, so the provider's after-tool for the call is a duplicate.
    pub(crate) fn mark(&self) {
        self.store.mark_direct_completion(self.scope, &self.data);
    }
}

/// The scope ids only: the call data holds arguments, which are never printed.
impl std::fmt::Debug for DirectCompletionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectCompletionTarget")
            .field("session", &self.scope.session)
            .field("project", &self.scope.project)
            .finish_non_exhaustive()
    }
}

impl CallContext {
    /// The context of caller session `session_id` in `project_id`, with no authority
    /// and no policy cell filled.
    pub fn new(session_id: impl Into<String>, project_id: Option<String>) -> Self {
        Self {
            session_id: session_id.into(),
            project_id,
            effect_authority: None,
            worker_fence: None,
            operator_after: None,
            operator_setup: None,
            cli_internal: false,
            policy_not_after: OnceLock::new(),
            request_budget: None,
            policy_stamp: OnceLock::new(),
            native_rewrite_stamp: OnceLock::new(),
            authorized_scope: OnceLock::new(),
            direct_completion: OnceLock::new(),
            failure_attempt: OnceLock::new(),
            original_failure_identity: OnceLock::new(),
        }
    }

    /// Sets where completion records this call's step completion; a second offer is ignored,
    /// so a call is marked at most once.
    pub(crate) fn offer_direct_completion(&self, target: DirectCompletionTarget) {
        let _ = self.direct_completion.set(target);
    }

    /// Where completion records this call's step completion, if the policy pass offered one.
    pub(crate) fn direct_completion(&self) -> Option<&DirectCompletionTarget> {
        self.direct_completion.get()
    }

    pub(crate) fn bind_failure_writer(&self, writer: Arc<FailureWriter>) {
        let attempt = self
            .failure_attempt
            .get_or_init(|| Arc::new(FailureAttempt::new(writer)));
        if let Some(budget) = &self.request_budget {
            let _ = budget.failure_attempt.set(Arc::clone(attempt));
        }
    }

    pub(super) fn preserve_failure_identity(&self, call: &CanonicalCall) {
        self.original_failure_identity
            .get_or_init(|| gateway_identity(&call.server, &call.tool, &call.arguments));
    }

    pub(crate) fn failure_identity(&self, call: &CanonicalCall) -> OpenToolErrorIdentity {
        self.original_failure_identity
            .get()
            .cloned()
            .unwrap_or_else(|| gateway_identity(&call.server, &call.tool, &call.arguments))
    }

    pub(super) fn policy_deadline(&self, limit: std::time::Duration) -> tokio::time::Instant {
        let cap = tokio::time::Instant::now() + limit;
        self.request_budget
            .as_ref()
            .and_then(|budget| budget.deadline())
            .map_or(cap, |deadline| cap.min(deadline))
    }

    /// The final call authorized by the in-process hook policy.
    pub fn native_rewrite_stamp(&self) -> Option<&CanonicalCall> {
        self.native_rewrite_stamp.get()
    }

    pub(crate) fn authorize_native_rewrite(
        &self,
        call: &CanonicalCall,
        scope: AuthorizedScope,
    ) -> Result<(), PolicyError> {
        if self.policy_stamp.get().is_some()
            || Some(scope.authority()) != self.effect_authority.as_ref()
        {
            return Err(PolicyError::Refused);
        }
        self.authorized_scope
            .set(scope)
            .map_err(|_| PolicyError::Refused)?;
        self.native_rewrite_stamp
            .set(call.clone())
            .map_err(|_| PolicyError::Refused)
    }

    /// This context carrying `authority`.
    pub fn with_authority(mut self, authority: EffectAuthority) -> Self {
        self.effect_authority = Some(authority);
        self
    }

    /// This context marked as the CLI's own internal call or not.
    pub fn with_cli_internal(mut self, cli_internal: bool) -> Self {
        self.cli_internal = cli_internal;
        self
    }
}

/// Two contexts are equal when they name the same caller with the same authority; the
/// per-call policy cells are not compared.
impl PartialEq for CallContext {
    fn eq(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.project_id == other.project_id
            && self.effect_authority == other.effect_authority
            && self.operator_after == other.operator_after
            && self.operator_setup == other.operator_setup
    }
}

impl Eq for CallContext {}

/// What one policy decision was made under: the worker generation that answered, the
/// ticket the policy issued for the decided call, and the payload it answers when the
/// decided names resolve nowhere.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyStamp {
    pub generation: u64,
    pub ticket: Option<String>,
    pub unresolved: Option<Value>,
}

/// A canonicalized `call_tool` request: the inner server and tool, and the
/// tool's arguments object.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalCall {
    pub server: String,
    pub tool: String,
    pub arguments: Map<String, Value>,
}

/// What the policy pass decided for one call.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyOutcome {
    /// Dispatch the call as given.
    Allow,
    /// Dispatch nothing and answer this payload.
    Deny(Value),
    /// Dispatch a complete replacement authorized by the native hook policy.
    NativeRewrite {
        call: CanonicalCall,
        scope: Box<AuthorizedScope>,
    },
    /// Merge `arguments` shallowly over the call's and resolve the route once more.
    Rewrite {
        server: String,
        tool: String,
        arguments: Map<String, Value>,
    },
}

/// Why the policy pass gave no outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// The policy worker or its channel failed.
    Unavailable,
    /// The policy evaluator refused to evaluate the call.
    Refused,
}

impl PolicyError {
    /// The error text of a call this ended before its dispatch.
    pub(super) fn text(self) -> &'static str {
        match self {
            Self::Unavailable => "policy evaluation unavailable",
            Self::Refused => "policy evaluation refused",
        }
    }
}

/// The outcome of evaluating scope for a verified canonical call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScopeEvaluation {
    NotEvaluated,
    NoMatch,
    Decision(ToolScope),
}

/// The object-safe async policy seam a Native backend entry requires.
pub trait PreDispatch: Send + Sync {
    /// How long the gateway waits for `before` to answer.
    fn deadline(&self) -> Duration;

    /// Evaluates one call in its caller context.
    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>>;

    /// Classifies the final canonical operation independently of the routing decision.
    fn evaluate_tool_scope<'a>(
        &'a self,
        _context: &'a CallContext,
        _caller: &'a VerifiedScopeCaller<'_>,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        Box::pin(async { Ok(ToolScopeEvaluation::NotEvaluated) })
    }

    /// Whether a decision made under `stamp` still authorizes an effect. A policy that
    /// stamps nothing admits every effect.
    fn admits_effect(&self, _stamp: &PolicyStamp) -> bool {
        true
    }
}

/// Evaluate installed scope for a verified caller under the gateway's policy deadline.
pub fn evaluate_verified_installed_scope<'a>(
    driver: &'a PassDriver,
    pool: &'a Arc<Pool>,
    caller: &VerifiedScopeCaller<'_>,
    call: &'a CanonicalCall,
) -> impl Future<Output = Result<Option<ToolScope>, PolicyError>> + Send + use<'a> {
    let (session, project, machine) = caller.ids();
    let verified = parse_scope_session(session, project, machine, caller.run_id());
    async move { evaluate_scope_for_session(driver, pool, verified?, call).await }
}

fn parse_scope_session(
    session: &str,
    project: &str,
    machine: &str,
    run: Option<&str>,
) -> Result<ScopeSessionIdentity, PolicyError> {
    Ok(ScopeSessionIdentity {
        session: session.parse().map_err(|_| PolicyError::Refused)?,
        project: project.parse().map_err(|_| PolicyError::Refused)?,
        machine: machine.parse().map_err(|_| PolicyError::Refused)?,
        required_run: run
            .map(str::parse)
            .transpose()
            .map_err(|_| PolicyError::Refused)?,
    })
}

async fn evaluate_scope_for_session(
    driver: &PassDriver,
    pool: &Arc<Pool>,
    verified: ScopeSessionIdentity,
    call: &CanonicalCall,
) -> Result<Option<ToolScope>, PolicyError> {
    let owner = read_scope_owner(pool, verified).await?;
    let session = installed_scope::AdmittedScopeSession {
        session_id: owner.identity.session,
        project_id: owner.identity.project,
        is_spawned_agent: owner.run.is_some(),
    };
    let decision = installed_scope::evaluate_installed_scope_from_hub(
        driver,
        Arc::clone(pool),
        session,
        call.clone(),
        owner.run.as_ref().map(|run| run.definition_name.as_str()),
    )
    .await?;
    owner.verify_current(read_scope_owner(pool, verified).await?)?;
    Ok(decision.map(|decision| decision.decision.scope))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScopeSessionIdentity {
    session: Uuid,
    project: Uuid,
    machine: Uuid,
    required_run: Option<Uuid>,
}

#[derive(Debug, PartialEq, Eq)]
struct ScopeOwner {
    identity: ScopeSessionIdentity,
    depth: Option<i32>,
    run: Option<ScopeRun>,
}

impl ScopeOwner {
    fn verify_current(&self, current: Self) -> Result<(), PolicyError> {
        if *self != current {
            return Err(PolicyError::Unavailable);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ScopeRun {
    id: Uuid,
    definition_name: String,
}

/// The installed-scope evaluator the gateway policy and a hook's inline calls share: the hook
/// driver's own pass over the hub. It answers only for a memory write; every other call is
/// not evaluated, so a session without a definition binding keeps its other Native tools.
pub(crate) struct InstalledScope {
    driver: Arc<PassDriver>,
    pool: Arc<Pool>,
}

impl InstalledScope {
    pub(crate) fn new(driver: Arc<PassDriver>, pool: Arc<Pool>) -> Self {
        Self { driver, pool }
    }

    /// An evaluator over `pool` with a pass of its own, for a fixture with no hook driver.
    #[cfg(test)]
    pub(crate) fn fixture(pool: Arc<Pool>) -> Self {
        use gobby_workflows::engine::compiled::{CompiledRules, rule_functions};
        use gobby_workflows::templates::Templates;
        let rules = CompiledRules::new(Arc::new(rule_functions), Arc::new(Templates::new()));
        Self::new(Arc::new(PassDriver::new(rules)), pool)
    }

    /// The installed scope of `caller`'s memory write `call`: `NoMatch` when no rule
    /// classifies it, and `NotEvaluated` for any call that is not a memory write.
    pub(crate) async fn memory_write_scope(
        &self,
        caller: &VerifiedScopeCaller<'_>,
        call: &CanonicalCall,
    ) -> Result<ToolScopeEvaluation, PolicyError> {
        if !super::in_process::requires_memory_write_scope(&call.server, &call.tool) {
            return Ok(ToolScopeEvaluation::NotEvaluated);
        }
        evaluate_scope(&self.driver, &self.pool, caller, call).await
    }
}

/// The installed scope of `caller`'s `call`, with no rule matching it read as `NoMatch`.
async fn evaluate_scope(
    driver: &PassDriver,
    pool: &Arc<Pool>,
    caller: &VerifiedScopeCaller<'_>,
    call: &CanonicalCall,
) -> Result<ToolScopeEvaluation, PolicyError> {
    Ok(
        evaluate_verified_installed_scope(driver, pool, caller, call)
            .await?
            .map_or(ToolScopeEvaluation::NoMatch, ToolScopeEvaluation::Decision),
    )
}

#[cfg(test)]
struct FixtureEffectPolicy<'a> {
    driver: &'a PassDriver,
    pool: &'a Arc<Pool>,
}

#[cfg(test)]
impl PreDispatch for FixtureEffectPolicy<'_> {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }

    fn evaluate_tool_scope<'a>(
        &'a self,
        _context: &'a CallContext,
        caller: &'a VerifiedScopeCaller<'_>,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        Box::pin(evaluate_scope(self.driver, self.pool, caller, call))
    }
}

async fn read_scope_owner(
    pool: &Pool,
    verified: ScopeSessionIdentity,
) -> Result<ScopeOwner, PolicyError> {
    let row = pool
        .read_snapshot(async |tx| {
            tx.query_opt(
                "SELECT s.project_id, s.machine_id, s.agent_depth, s.agent_run_id, r.agent_name
                     FROM sessions AS s
                     LEFT JOIN agent_runs AS r ON r.id = s.agent_run_id
                         AND r.machine_id = s.machine_id AND r.child_session_id = s.id
                     WHERE s.id = $1",
                &[&verified.session],
            )
            .await
        })
        .await
        .map_err(|_| PolicyError::Unavailable)?
        .ok_or(PolicyError::Unavailable)?;
    let project: Option<Uuid> = row.try_get(0).map_err(|_| PolicyError::Unavailable)?;
    let machine: Option<Uuid> = row.try_get(1).map_err(|_| PolicyError::Unavailable)?;
    if project != Some(verified.project) || machine != Some(verified.machine) {
        return Err(PolicyError::Refused);
    }
    let depth: Option<i32> = row.try_get(2).map_err(|_| PolicyError::Unavailable)?;
    let run_id: Option<Uuid> = row.try_get(3).map_err(|_| PolicyError::Unavailable)?;
    // A run-owned credential constrains persisted ownership. Session credentials
    // carry no run, so the owner is resolved from the stored child relation alone.
    if verified.required_run.is_some() && verified.required_run != run_id {
        return Err(PolicyError::Refused);
    }
    let run = match run_id {
        Some(id) => {
            let name: Option<String> = row.try_get(4).map_err(|_| PolicyError::Unavailable)?;
            let definition_name = name
                .filter(|name| !name.is_empty())
                .ok_or(PolicyError::Refused)?;
            Some(ScopeRun {
                id,
                definition_name,
            })
        }
        None if depth.unwrap_or_default() == 0 => None,
        None => return Err(PolicyError::Refused),
    };
    Ok(ScopeOwner {
        identity: verified,
        depth,
        run,
    })
}

#[test]
fn installed_scope_refuses_owner_drift_after_evaluation() {
    let identity = ScopeSessionIdentity {
        session: Uuid::from_u128(1),
        project: Uuid::from_u128(2),
        machine: Uuid::from_u128(3),
        required_run: None,
    };
    let owner = |run_id| ScopeOwner {
        identity,
        depth: Some(1),
        run: Some(ScopeRun {
            id: Uuid::from_u128(run_id),
            definition_name: "fixture-definition".into(),
        }),
    };
    assert_eq!(owner(4).verify_current(owner(4)), Ok(()));
    assert_eq!(
        owner(4).verify_current(owner(5)),
        Err(PolicyError::Unavailable)
    );
}

/// The hook point after a native dispatch: called once per dispatched call with the call
/// as dispatched and the tool's raw result, before that result is shaped for the client.
pub trait PostDispatch: Send + Sync {
    /// Verify the native completion authority before entering the handler.
    fn arm_native<'a>(
        &'a self,
        _finish: &'a super::completion::Finish<'_>,
    ) -> BoxFut<'a, Result<Option<super::completion::native_after::ArmedNativeAfter>, Value>> {
        Box::pin(async { Ok(None) })
    }

    /// Observes one dispatched call and its result.
    fn after<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
        result: &'a Value,
    ) -> BoxFut<'a, ()>;

    /// The result a dispatched call answers with once the hook has run. By default `after`
    /// observes the result and it answers unchanged; a hook that completes calls answers
    /// what completion made of it.
    fn complete<'a>(&'a self, input: CompletionInput<'a>) -> BoxFut<'a, Value> {
        Box::pin(async move {
            if let Some(budget) = &input.context.request_budget
                && input.scope.check_dispatched(&input.dispatched_pair).is_ok()
            {
                budget.result_known();
                super::completion::publish_inline_reply(budget, &input.result, input.form);
            }
            self.after(input.context, input.fin, &input.result).await;
            input.result
        })
    }
}

/// The post-dispatch hook that does nothing, the one every native dispatch runs while no
/// other is bound.
pub struct NoPostDispatch;

impl PostDispatch for NoPostDispatch {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}
