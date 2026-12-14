//! Dormant closure-policy contract shared by the Tasks and rule families.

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
