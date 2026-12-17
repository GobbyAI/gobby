use std::collections::BTreeMap;

use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use super::{DreamStore, DreamStoreError};

/// The validated action, its proposals, and the evidence captured at selection.
pub struct DecisionDraft {
    pub proposals: Vec<Value>,
    pub effective_action: Value,
    pub candidate: Option<Value>,
}

#[derive(Debug, Clone, Copy)]
pub enum DecisionStatus {
    Planned,
    Applied,
    Noop,
    Skipped,
    Failed,
    Interrupted,
}

impl DecisionStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Applied => "applied",
            Self::Noop => "noop",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

impl DreamStore {
    /// Record one unit of evidence before applying any of its actions.
    pub async fn stage_decisions(
        &self,
        run_id: Uuid,
        decisions: &[DecisionDraft],
    ) -> Result<Vec<Uuid>, DreamStoreError> {
        if decisions.is_empty() {
            return Ok(Vec::new());
        }
        self.pool
            .transaction(None, async |tx| {
                // The run row serializes ordinal allocation across overlapping batches.
                let run = tx.query_opt(
                    "SELECT status FROM memory_dream_runs WHERE id = $1 FOR UPDATE",
                    &[&run_id],
                )
                .await?
                .ok_or(DreamStoreError::UnknownRun(run_id))?;
                if !matches!(run.try_get::<_, &str>(0)?, "started" | "running") {
                    return Err(DreamStoreError::InactiveRun(run_id));
                }
                let row = tx
                    .query_one(
                        "SELECT COALESCE(MAX(ordinal), 0) FROM memory_dream_decisions
                         WHERE run_id = $1",
                        &[&run_id],
                    )
                    .await?;
                let unit: i32 = row.try_get(0)?;
                let mut ordinal = unit;
                let mut ids = Vec::with_capacity(decisions.len());
                for decision in decisions {
                    ordinal = ordinal
                        .checked_add(1)
                        .ok_or(DreamStoreError::DecisionOrdinalOverflow)?;
                    let id = Uuid::new_v4();
                    let proposals = decision
                        .proposals
                        .iter()
                        .map(|proposal| {
                            let mut proposal = proposal
                                .as_object()
                                .cloned()
                                .ok_or(DreamStoreError::InvalidDecisionEvidence)?;
                            proposal.insert("unit".into(), json!(unit));
                            Ok(Value::Object(proposal))
                        })
                        .collect::<Result<Vec<_>, DreamStoreError>>()?;
                    let mut effective = decision.effective_action.clone();
                    let candidate = decision.candidate.as_ref();
                    if effective["action"] == "promote"
                        && candidate.and_then(|candidate| candidate.get("is_global"))
                            == Some(&Value::Bool(true))
                    {
                        effective["action"] = json!("keep");
                        effective["normalization"] = json!("already global");
                    }
                    let proposals = Value::Array(proposals).to_string();
                    let effective = effective.to_string();
                    let candidate = candidate.map(Value::to_string);
                    tx.execute(
                        "INSERT INTO memory_dream_decisions
                         (id, run_id, ordinal, proposals, effective_action, candidate, status)
                         VALUES ($1, $2, $3, $4::text::jsonb, $5::text::jsonb, $6::text::jsonb, 'pending')",
                        &[&id, &run_id, &ordinal, &proposals, &effective, &candidate],
                    )
                    .await?;
                    ids.push(id);
                }
                Ok(ids)
            })
            .await
    }

    /// Merge diagnostics while preserving an outcome committed by the action transaction.
    pub async fn finish_decision(
        &self,
        id: Uuid,
        status: DecisionStatus,
        outcome: &Value,
    ) -> Result<(), DreamStoreError> {
        let outcome = outcome.to_string();
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE memory_dream_decisions SET
                         status = CASE WHEN status IN ('applied', 'noop', 'skipped')
                                       THEN status ELSE $2 END,
                         outcome = outcome || $3::text::jsonb, completed_at = now()
                     WHERE id = $1",
                    &[&id, &status.as_str(), &outcome],
                )
                .await?;
                Ok(())
            })
            .await
    }

    pub async fn decision_status(&self, id: Uuid) -> Result<Value, DreamStoreError> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT status, outcome::text AS outcome FROM memory_dream_decisions WHERE id = $1",
                &[&id],
            )
            .await?
            .ok_or(DreamStoreError::UnknownDecision(id))?;
        let status: &str = row.try_get("status")?;
        let outcome: Value = serde_json::from_str(row.try_get("outcome")?)?;
        let outcome = match outcome {
            Value::String(encoded) => serde_json::from_str(&encoded)?,
            value => value,
        };
        Ok(json!({"status": status, "outcome": outcome}))
    }

    /// Page decisions by stable ordinal, with snapshots for historical runs without evidence.
    pub async fn decision_page(
        &self,
        run_id: Uuid,
        offset: i64,
        limit: i64,
    ) -> Result<Value, DreamStoreError> {
        if offset < 0 || !(1..=100).contains(&limit) {
            return Err(DreamStoreError::InvalidDecisionPage);
        }
        let connection = self.pool.get().await?;
        if connection
            .query_opt("SELECT 1 FROM memory_dream_runs WHERE id = $1", &[&run_id])
            .await?
            .is_none()
        {
            return Err(DreamStoreError::UnknownRun(run_id));
        }
        let probe_limit = limit + 1;
        let rows = connection
            .query(
                "SELECT to_jsonb(d)::text FROM memory_dream_decisions AS d
                 WHERE run_id = $1 ORDER BY ordinal LIMIT $2 OFFSET $3",
                &[&run_id, &probe_limit, &offset],
            )
            .await?;
        let historical = rows.is_empty()
            && connection
                .query_opt(
                    "SELECT 1 FROM memory_dream_decisions WHERE run_id = $1 LIMIT 1",
                    &[&run_id],
                )
                .await?
                .is_none();
        let mut decisions = page_rows(&rows, limit as usize)?;
        for decision in &mut decisions {
            for key in ["proposals", "effective_action", "candidate", "outcome"] {
                if let Some(text) = decision[key].as_str() {
                    decision[key] = serde_json::from_str(text)?;
                }
            }
        }
        let mut page = json!({
            "run_id": run_id,
            "decisions": decisions,
            "next_offset": next_offset(&rows, offset, limit),
            "historical_rationale_missing": historical,
        });
        if historical {
            let snapshots = connection
                .query(
                    "SELECT to_jsonb(s)::text FROM memory_dream_snapshots AS s
                     WHERE run_id = $1 ORDER BY id LIMIT $2 OFFSET $3",
                    &[&run_id, &probe_limit, &offset],
                )
                .await?;
            page["snapshots"] = json!(page_rows(&snapshots, limit as usize)?);
            page["next_offset"] = json!(next_offset(&snapshots, offset, limit));
        }
        Ok(page)
    }
}

fn page_rows(rows: &[Row], limit: usize) -> Result<Vec<Value>, DreamStoreError> {
    rows.iter()
        .take(limit)
        .map(|row| Ok(serde_json::from_str(row.try_get(0)?)?))
        .collect()
}

fn next_offset(rows: &[Row], offset: i64, limit: i64) -> Option<i64> {
    // Each per-run ordinal or snapshot ID is an integer, so another page
    // can exist only when this offset falls well within the i64 range.
    (rows.len() > limit as usize).then(|| offset + limit)
}

/// Seal pending decisions and compute their contribution to the run summary.
pub(super) async fn seal_decisions(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<Map<String, Value>>, DreamStoreError> {
    tx.execute(
        r#"UPDATE memory_dream_decisions
           SET status = 'interrupted', completed_at = now(),
               outcome = outcome || '{"error":"source run interrupted before a recorded outcome"}'::jsonb
           WHERE run_id = $1 AND status = 'pending'"#,
        &[&run_id],
    )
    .await?;
    let rows = tx
        .query(
            "SELECT status, effective_action->>'action' AS action, COUNT(*) AS n,
                 SUM(COALESCE((outcome->>'mutations')::int, 0)) AS mutations,
                 COUNT(*) FILTER (WHERE outcome ? 'error') AS errors
             FROM memory_dream_decisions WHERE run_id = $1
             GROUP BY status, effective_action->>'action'",
            &[&run_id],
        )
        .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let (mut mutations, mut noops, mut skipped, mut errors, mut decision_count) =
        (0_i64, 0_i64, 0_i64, 0_i64, 0_i64);
    let mut effective_actions = BTreeMap::<String, i64>::new();
    for row in rows {
        let count: i64 = row.try_get("n")?;
        let status: &str = row.try_get("status")?;
        decision_count += count;
        mutations += row.try_get::<_, i64>("mutations")?;
        errors += row.try_get::<_, i64>("errors")?;
        match status {
            "noop" => noops += count,
            "skipped" => skipped += count,
            _ => {}
        }
        let action: Option<String> = row.try_get("action")?;
        *effective_actions
            .entry(action.unwrap_or_else(|| "None".into()))
            .or_default() += count;
    }
    let proposed_actions: BTreeMap<String, i64> = tx
        .query(
            "SELECT COALESCE(proposal->'proposal'->>'action', 'invalid'), COUNT(*)
             FROM (
                 SELECT DISTINCT proposal FROM memory_dream_decisions,
                     jsonb_array_elements(proposals) AS proposal WHERE run_id = $1
             ) AS proposed
             GROUP BY COALESCE(proposal->'proposal'->>'action', 'invalid')",
            &[&run_id],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, tokio_postgres::Error>>()?;
    Ok(Some(Map::from_iter([
        ("mutations".into(), json!(mutations)),
        ("noops".into(), json!(noops)),
        ("skipped".into(), json!(skipped)),
        ("errors".into(), json!(errors)),
        ("decision_count".into(), json!(decision_count)),
        ("effective_actions".into(), json!(effective_actions)),
        ("proposed_actions".into(), json!(proposed_actions)),
    ])))
}
