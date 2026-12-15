//! The pre-dispatch policy seam. The gateway awaits `PreDispatch::before`
//! exactly once per intercepted Native call, under `deadline()`, after the
//! caller context is seeded and before the tool is dispatched. No production
//! implementation is bound yet; the preflight client is the intended one.

use std::sync::OnceLock;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::ToolScope;
use serde_json::{Map, Value};

use super::authority::{AuthorizedScope, EffectAuthority};
use super::completion::CompletionInput;

#[cfg(test)]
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
    /// Whether the call is the CLI's own internal call, which the policy pass is told.
    pub cli_internal: bool,
    /// The one instant the policy pass must answer by, set by the dispatcher.
    pub policy_not_after: OnceLock<tokio::time::Instant>,
    /// What the policy decision was made under, set by the policy.
    pub policy_stamp: OnceLock<PolicyStamp>,
    /// The scope an allowing policy pass authorized, set by the policy.
    pub authorized_scope: OnceLock<AuthorizedScope>,
}

impl CallContext {
    /// The context of caller session `session_id` in `project_id`, with no authority
    /// and no policy cell filled.
    pub fn new(session_id: impl Into<String>, project_id: Option<String>) -> Self {
        Self {
            session_id: session_id.into(),
            project_id,
            effect_authority: None,
            cli_internal: false,
            policy_not_after: OnceLock::new(),
            policy_stamp: OnceLock::new(),
            authorized_scope: OnceLock::new(),
        }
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
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Option<ToolScope>> {
        Box::pin(async { None })
    }

    /// Whether a decision made under `stamp` still authorizes an effect. A policy that
    /// stamps nothing admits every effect.
    fn admits_effect(&self, _stamp: &PolicyStamp) -> bool {
        true
    }
}

/// The hook point after a native dispatch: called once per dispatched call with the call
/// as dispatched and the tool's raw result, before that result is shaped for the client.
pub trait PostDispatch: Send + Sync {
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
