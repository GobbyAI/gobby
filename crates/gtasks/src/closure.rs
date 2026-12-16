//! Dormant closure-policy contract shared by the Tasks and rule families.

use std::fmt;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The transaction-captured input to closure evaluation, matching
/// `src/gobby/tasks/closure_policy.py` lines 21–29.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureSnapshot {
    /// The closure event: `task_close` or `task_land`.
    pub event: String,
    pub task: Map<String, Value>,
    pub caller: Map<String, Value>,
    pub reason: String,
    /// Existing task-attestation wire records, in snapshot order.
    pub attestations: Vec<Value>,
    pub facts: Map<String, Value>,
}

/// The evaluator's exact decision and revision identifiers, matching
/// `src/gobby/tasks/closure_policy.py` lines 32–37.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureDecision {
    pub allowed: bool,
    /// Ordered, verbatim reasons returned by the evaluator.
    pub blockers: Vec<String>,
    pub policy_revision: String,
    pub snapshot_revision: String,
}

/// Closure evaluation over an immutable, transaction-captured snapshot.
/// Implementations neither query the database nor apply mutable effects.
pub trait ClosurePolicy: Send + Sync {
    /// `agent` is the selected agent definition body captured by the snapshot
    /// transaction. `rules` are that transaction's effective rule rows, in
    /// their captured order. See `src/gobby/tasks/closure_snapshot.py` lines
    /// 138–269 and `src/gobby/tasks/closure_policy.py` lines 40–91.
    fn evaluate(
        &self,
        snapshot: &ClosureSnapshot,
        agent: &Value,
        rules: &[Value],
    ) -> ClosureDecision;
}

/// Why the close service's evaluation boundary produced no decision. A failed or timed-out
/// evaluation is never a policy decision: the close refuses as `closure_snapshot_unavailable`
/// (D41), and an ancestor it reached stays open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosureEvaluationError {
    /// The evaluating owner reported a failure.
    Failed(String),
    /// The evaluating owner did not answer within its deadline.
    TimedOut,
}

impl fmt::Display for ClosureEvaluationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(cause) => write!(f, "closure evaluation failed: {cause}"),
            Self::TimedOut => f.write_str("closure evaluation timed out"),
        }
    }
}

impl std::error::Error for ClosureEvaluationError {}

/// The close service's fallible, asynchronous evaluation boundary. It receives the same
/// captured inputs as [`ClosurePolicy::evaluate`]; an owner that runs a [`ClosurePolicy`]
/// elsewhere reports its own failure or deadline here instead of a decision.
pub trait ClosureEvaluator: Send + Sync {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        agent: &'a Value,
        rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>>;
}

/// A closure evaluator supplied by the daemon through the family context.
pub struct ClosureEvaluatorPort(pub Arc<dyn ClosureEvaluator>);
