use std::time::SystemTime;

use gobby_core::{
    embedding_generation::EmbeddingGenerationState,
    postgres_pool::{Transaction, TransactionError},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamAction, DreamStore, PlannedAction, actions, journal, plan};
use crate::{
    store::StoreError,
    write::store::{append, lock_memories},
};

/// Failure to validate an effective plan or commit a candidate action.
#[derive(Debug, thiserror::Error)]
pub enum DreamApplyError {
    #[error("invalid dream plan")]
    InvalidPlan,
    #[error("dream retention must be at least one day")]
    InvalidRetention,
    #[error("dream action transaction failed")]
    Transaction(#[from] TransactionError),
    #[error("memory dream write failed")]
    Write(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("dream snapshot returned invalid JSON")]
    Json(#[from] serde_json::Error),
    #[error("dream snapshot returned an invalid timestamp")]
    Timestamp(#[from] chrono::ParseError),
    #[error("memory dream service is shutting down")]
    ShuttingDown,
    #[error("unknown dream run: {0}")]
    UnknownRun(Uuid),
    #[error("dream run {0} no longer accepts actions")]
    InactiveRun(Uuid),
    #[error("unknown decision {decision_id} for dream run {run_id}")]
    UnknownDecision { run_id: Uuid, decision_id: Uuid },
    #[error("dream decision {0} does not match its planned action and selected memory")]
    DecisionMismatch(Uuid),
    #[error("Memory content already exists in this project/global scope")]
    DuplicateContent,
}

impl From<StoreError> for DreamApplyError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Transaction(error) => Self::Transaction(error),
            error => Self::Write(Box::new(error)),
        }
    }
}

/// Committed journal for an action, including a keep that only advances the cursor.
#[derive(Debug)]
pub struct AppliedAction {
    pub snapshot_id: i32,
    pub before: Value,
    pub after: Value,
}

impl DreamStore {
    /// Validate the entire effective plan, then commit each action independently.
    ///
    /// A stale selection or an already settled decision produces `None`. If a
    /// transaction fails, earlier actions retain their committed journal and outcome.
    pub async fn apply_plan(
        &self,
        run_id: Uuid,
        actions: &[PlannedAction],
        stamp: SystemTime,
    ) -> Result<Vec<Option<AppliedAction>>, DreamApplyError> {
        plan::validate(actions)?;
        let projections = EmbeddingGenerationState::new(self.pool.clone());
        let mut results = Vec::with_capacity(actions.len());
        for candidate in actions {
            let result = self
                .pool
                .transaction(None, async |tx| {
                    apply_action(tx, &projections, run_id, candidate, stamp).await
                })
                .await?;
            results.push(result);
        }
        Ok(results)
    }
}

async fn apply_action(
    tx: &Transaction<'_>,
    projections: &EmbeddingGenerationState,
    run_id: Uuid,
    candidate: &PlannedAction,
    stamp: SystemTime,
) -> Result<Option<AppliedAction>, DreamApplyError> {
    // Take the run lock before the decision lock, as run finalization does.
    let run = tx
        .query_opt(
            "SELECT status FROM memory_dream_runs WHERE id = $1 FOR SHARE",
            &[&run_id],
        )
        .await?
        .ok_or(DreamApplyError::UnknownRun(run_id))?;
    if !matches!(run.get::<_, &str>(0), "started" | "running") {
        return Err(DreamApplyError::InactiveRun(run_id));
    }
    let action = candidate.effective_action();
    if let Some(decision_id) = candidate.decision_id {
        let decision = tx
            .query_opt(
                "SELECT status, effective_action::text, COALESCE(candidate::text, 'null')
                 FROM memory_dream_decisions
                 WHERE id = $1 AND run_id = $2 FOR UPDATE",
                &[&decision_id, &run_id],
            )
            .await?
            .ok_or(DreamApplyError::UnknownDecision {
                run_id,
                decision_id,
            })?;
        if decision.get::<_, &str>(0) != "pending" {
            return Ok(None);
        }
        let stored_action = serde_json::from_str(decision.get(1))?;
        let stored_candidate = serde_json::from_str(decision.get(2))?;
        if !candidate.matches_decision(&stored_action, &stored_candidate) {
            return Err(DreamApplyError::DecisionMismatch(decision_id));
        }
    }
    lock_memories(tx, std::iter::once(candidate.memory_id)).await?;
    let Some(before) = journal::selected_memory(tx, candidate).await? else {
        settle_decision(
            tx,
            candidate.decision_id,
            "skipped",
            None,
            json!({"reason": "selected memory changed or was deleted", "mutations": 0}),
        )
        .await?;
        return Ok(None);
    };
    let snapshot_id =
        journal::insert(tx, run_id, candidate.memory_id, action.as_str(), &before).await?;
    actions::update_memory(tx, candidate, action, stamp).await?;
    let mutated = !matches!(action, DreamAction::Keep);
    if mutated {
        let tombstone = matches!(action, DreamAction::Review | DreamAction::Delete);
        append(tx, projections, candidate.memory_id, tombstone).await?;
    }
    let after = journal::read_memory(tx, candidate.memory_id).await?;
    journal::complete(tx, snapshot_id, &after).await?;
    settle_decision(
        tx,
        candidate.decision_id,
        if mutated { "applied" } else { "noop" },
        Some(snapshot_id),
        json!({"mutations": i32::from(mutated)}),
    )
    .await?;
    Ok(Some(AppliedAction {
        snapshot_id,
        before,
        after,
    }))
}

async fn settle_decision(
    tx: &Transaction<'_>,
    decision_id: Option<Uuid>,
    status: &str,
    snapshot_id: Option<i32>,
    outcome: Value,
) -> Result<(), DreamApplyError> {
    if let Some(decision_id) = decision_id {
        tx.execute(
            "UPDATE memory_dream_decisions SET
                 status = $2, snapshot_id = $3, outcome = $4::text::jsonb, completed_at = now()
             WHERE id = $1",
            &[&decision_id, &status, &snapshot_id, &outcome.to_string()],
        )
        .await?;
    }
    Ok(())
}
