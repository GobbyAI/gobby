//! The pre-dispatch policy seam. The gateway awaits `PreDispatch::before`
//! exactly once per intercepted Native call, under `deadline()`, after the
//! caller context is seeded and before the tool is dispatched. No production
//! implementation is bound yet; the preflight client is the intended one.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

/// The caller context seeded before the policy pass: the resolved caller
/// session and that session's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallContext {
    pub session_id: String,
    pub project_id: Option<String>,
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
