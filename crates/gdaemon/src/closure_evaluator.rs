//! The interim closure-policy evaluator (D41): native closes, ancestor auto-closes and
//! landings ask Python's `evaluate_closure_policy` through one dormant worker op.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureEvaluatorPort,
    ClosureSnapshot,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

/// The worker op that evaluates one close against the held rows.
pub const CLOSURE_POLICY_OP: &str = "evaluate_closure_policy";

/// How long one evaluation may take: the protocol's own invoke cap, approved for this
/// dormant transport until the close no longer holds row locks across the await.
pub const EVALUATION_BOUND: Duration = INVOKE_DEADLINE;

/// The worker's answer: Python's `ClosureDecision` as the worker encodes a dataclass.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedDecision {
    #[serde(rename = "_type")]
    kind: String,
    allowed: bool,
    blockers: Vec<String>,
    policy_revision: String,
    snapshot_revision: String,
}

/// Asks the worker's `evaluate_closure_policy` op for every closure decision.
pub struct WorkerClosureEvaluator<C>(pub WorkerOps<C>);

impl<C: WorkerChannel + Send + Sync + 'static> WorkerClosureEvaluator<C> {
    /// Packages this worker evaluator for the Tasks family's startup context.
    pub fn family_port(self) -> ClosureEvaluatorPort {
        ClosureEvaluatorPort(Arc::new(self))
    }

    async fn ask(
        &self,
        snapshot: &ClosureSnapshot,
        agent: &Value,
        rules: &[Value],
    ) -> Result<ClosureDecision, ClosureEvaluationError> {
        let snapshot = serde_json::to_value(snapshot).map_err(|_| failed())?;
        let params = json!({"snapshot": snapshot, "agent": agent, "rules": rules});
        let reply = self
            .0
            .invoke(CLOSURE_POLICY_OP, params, Instant::now() + EVALUATION_BOUND)
            .await
            .map_err(|error| match error {
                OpError::Deadline => ClosureEvaluationError::TimedOut,
                OpError::NotServing
                | OpError::UnknownCommand
                | OpError::OpFailed(_)
                | OpError::Unwritten
                | OpError::Channel
                | OpError::Inadmissible => failed(),
            })?;
        decode(reply).ok_or_else(|| {
            ClosureEvaluationError::Failed(
                "the closure policy answer was not a decision".to_owned(),
            )
        })
    }
}

/// Every transport or refusal failure, with no worker text.
fn failed() -> ClosureEvaluationError {
    ClosureEvaluationError::Failed("the closure policy worker call failed".to_owned())
}

/// Reads a typed decision whose verdict matches its blockers, as Python decides it.
fn decode(reply: Value) -> Option<ClosureDecision> {
    let answer: EncodedDecision = serde_json::from_value(reply).ok()?;
    if answer.kind != "ClosureDecision" || answer.allowed != answer.blockers.is_empty() {
        return None;
    }
    Some(ClosureDecision {
        allowed: answer.allowed,
        blockers: answer.blockers,
        policy_revision: answer.policy_revision,
        snapshot_revision: answer.snapshot_revision,
    })
}

impl<C: WorkerChannel + Send + Sync + 'static> ClosureEvaluator for WorkerClosureEvaluator<C> {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        agent: &'a Value,
        rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(self.ask(snapshot, agent, rules))
    }
}

#[cfg(test)]
mod tests;
