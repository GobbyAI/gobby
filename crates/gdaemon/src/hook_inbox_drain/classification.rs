//! Classify a native drain before admitting session and cron recovery.

use chrono::Utc;
use gobby_core::{
    family::{FamilyContext, lifecycle::HookError},
    postgres_pool::{Pool, Transaction, TransactionError},
    recovery_step::{BarrierOutcome, DrainFields, NativeRecoveryStep, StepInput, StepOutput},
    route_family::BoxFut,
};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct HookRecoveryPool(std::sync::RwLock<Option<Arc<Pool>>>);

impl HookRecoveryPool {
    pub(crate) fn publish(&self, pool: Option<Arc<Pool>>) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pool;
    }

    pub(crate) fn bind(self: &Arc<Self>, pool: Arc<Pool>) -> HookRecoveryPoolBinding {
        self.publish(Some(pool));
        HookRecoveryPoolBinding(Arc::clone(self))
    }

    fn get(&self) -> Option<Arc<Pool>> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Owned by `ActiveServices` for the lifetime of the published recovery pool.
pub(crate) struct HookRecoveryPoolBinding(Arc<HookRecoveryPool>);

impl Drop for HookRecoveryPoolBinding {
    fn drop(&mut self) {
        self.0.publish(None);
    }
}

pub(super) struct BarrierClassifier(pub(super) Arc<HookRecoveryPool>);

#[cfg(test)]
#[path = "classification/lease_pool_tests.rs"]
mod lease_pool_tests;

impl NativeRecoveryStep for BarrierClassifier {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            let drain = input
                .drain
                .ok_or_else(|| classification_error("missing drain fields"))?;
            let pool = self
                .0
                .get()
                .ok_or_else(|| classification_error("recovery pool is unavailable"))?;
            classify(&pool, drain).await.map(StepOutput::Outcome)
        })
    }
}

async fn classify(pool: &Pool, drain: &DrainFields) -> Result<BarrierOutcome, HookError> {
    let mut outcome = BarrierOutcome {
        settled: true,
        session_recovery_safe: true,
        ..BarrierOutcome::fail_closed()
    };
    if !drain.timed_out {
        return Ok(outcome);
    }

    let mut malformed_ids = 0;
    let mut parse_id = |id: &str| match Uuid::parse_str(id) {
        Ok(id) => Some(id),
        Err(_) => {
            malformed_ids += 1;
            None
        }
    };
    let sessions: Vec<_> = drain
        .unresolved_session_ids
        .iter()
        .filter_map(|id| parse_id(id).map(|key| (id.as_str(), key)))
        .collect();
    let runs: BTreeMap<_, _> = drain
        .unresolved_run_ids
        .iter()
        .filter_map(|id| parse_id(id).map(|key| (id.clone(), key)))
        .collect();
    if malformed_ids != 0 {
        tracing::warn!(malformed_ids, "ignoring malformed hook barrier identities");
    }

    let mut candidates = runs.clone();
    let mut excluded = BTreeSet::new();
    let mut lookup_failures = 0;
    for &(id, key) in &sessions {
        match lookup_session(pool, key).await {
            Ok(Some(Some(run))) => {
                candidates.insert(run.to_string(), run);
            }
            Ok(Some(None)) => {
                excluded.insert(id.to_owned());
            }
            Ok(None) => {}
            Err(_) => lookup_failures += 1,
        }
    }

    let mut fenced = 0;
    let mut unclassified = 0;
    for key in candidates.into_values() {
        match scan_run(pool, key).await? {
            RunScan::Settled => {}
            RunScan::Fenced(child) => {
                excluded.extend(child.map(|id| id.to_string()));
                fenced += 1;
            }
            RunScan::Unclassified(child) => {
                excluded.extend(child.map(|id| id.to_string()));
                unclassified += 1;
            }
            RunScan::LookupFailed => {
                unclassified += 1;
                lookup_failures += 1;
            }
        }
    }
    outcome.settled = fenced == 0 && unclassified == 0;
    outcome.session_recovery_safe = lookup_failures == 0;
    outcome.excluded_session_ids = excluded.into_iter().collect();
    tracing::debug!(
        fenced,
        unclassified,
        lookup_failures,
        excluded = outcome.excluded_session_ids.len(),
        replayed = drain.replayed,
        residue_hooks = drain.residue_hook_count,
        live_hooks = drain.live_hook_count,
        receipts = drain.receipt_count,
        "native hook barrier classification"
    );

    if !outcome.settled && outcome.session_recovery_safe {
        (outcome.queued_run_ids, outcome.queued_session_ids) = reread_queue(pool, &sessions, runs)
            .await
            .map_err(|_| classification_error("queued run reread failed"))?;
    }
    Ok(outcome)
}

async fn lookup_session(pool: &Pool, id: Uuid) -> Result<Option<Option<Uuid>>, TransactionError> {
    let ids = [id];
    pool.transaction(None, async |tx| {
        let rows = session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::None).await?;
        Ok(rows.into_iter().next().map(|row| row.agent_run_id))
    })
    .await
}

struct RunRow {
    status: String,
    child: Option<Uuid>,
    metadata: Option<Value>,
}

impl RunRow {
    fn terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "success" | "error" | "timeout" | "cancelled"
        )
    }

    fn fenced(&self) -> bool {
        let is_fenced = |value: &Value| {
            value.get("reconciliation_pending").and_then(Value::as_bool) == Some(true)
        };
        match self.metadata.as_ref() {
            Some(Value::String(encoded)) => {
                serde_json::from_str(encoded).as_ref().is_ok_and(is_fenced)
            }
            Some(value) => is_fenced(value),
            None => false,
        }
    }
}

async fn lookup_run(tx: &Transaction<'_>, id: Uuid) -> Result<Option<RunRow>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT status, child_session_id, resume_metadata_json FROM agent_runs WHERE id = $1",
            &[&id],
        )
        .await?;
    row.map(|row| {
        Ok(RunRow {
            status: row.try_get("status")?,
            child: row.try_get("child_session_id")?,
            metadata: row.try_get("resume_metadata_json")?,
        })
    })
    .transpose()
}

enum RunScan {
    Settled,
    Fenced(Option<Uuid>),
    Unclassified(Option<Uuid>),
    LookupFailed,
}

enum ScanError {
    Transaction,
    UnconfirmedFence,
}

impl From<TransactionError> for ScanError {
    fn from(_: TransactionError) -> Self {
        Self::Transaction
    }
}

async fn scan_run(pool: &Pool, id: Uuid) -> Result<RunScan, HookError> {
    let mut attempted_fence = false;
    let scan: Result<Option<RunScan>, ScanError> = pool
        .transaction(None, async |tx| {
            let Some(row) = lookup_run(tx, id).await? else {
                return Ok(Some(RunScan::Settled));
            };
            if row.terminal() {
                return Ok(Some(RunScan::Settled));
            }
            if !matches!(row.status.as_str(), "pending" | "running") {
                return Ok(Some(RunScan::Unclassified(row.child)));
            }

            attempted_fence = true;
            // Some Python-readable rows store an object encoded inside a JSONB string.
            // Normalize the current value during the update to preserve concurrent metadata edits.
            let updated = tx
                .query_opt(
                    "UPDATE agent_runs
                     SET resume_metadata_json = (CASE
                         WHEN jsonb_typeof(resume_metadata_json) = 'string'
                             AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                         THEN (resume_metadata_json #>> '{}')::jsonb
                         ELSE COALESCE(NULLIF(resume_metadata_json, 'null'::jsonb), '{}'::jsonb)
                     END) || $3::jsonb,
                         updated_at = $4
                     WHERE id = $1 AND status = $2
                     RETURNING resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb",
                    &[
                        &id,
                        &row.status,
                        &json!({"reconciliation_pending": true}),
                        &Utc::now(),
                    ],
                )
                .await?;
            let Some(updated) = updated else {
                return Ok(None);
            };
            if updated
                .try_get::<_, Option<bool>>(0)
                .map_err(TransactionError::from)?
                != Some(true)
            {
                return Err(ScanError::UnconfirmedFence);
            }
            Ok(Some(RunScan::Fenced(row.child)))
        })
        .await;
    match scan {
        Ok(Some(scan)) => Ok(scan),
        Ok(None) => Err(classification_error(
            "agent run changed during fence update",
        )),
        Err(ScanError::UnconfirmedFence) => {
            Err(classification_error("agent run fence was not recorded"))
        }
        Err(_) if attempted_fence => Err(classification_error("agent run fence update failed")),
        Err(_) => Ok(RunScan::LookupFailed),
    }
}

async fn reread_queue(
    pool: &Pool,
    sessions: &[(&str, Uuid)],
    mut candidates: BTreeMap<String, Uuid>,
) -> Result<(Vec<String>, Vec<String>), TransactionError> {
    // Read again after the first scan's fences commit. A run can have settled or
    // changed session links in the meantime.
    for &(_, key) in sessions {
        if let Some(Some(run)) = lookup_session(pool, key).await? {
            candidates.insert(run.to_string(), run);
        }
    }
    let mut queued_runs = Vec::new();
    let mut queued_sessions = BTreeSet::new();
    for (id, key) in candidates {
        let row: Option<RunRow> = pool
            .transaction(None, async |tx| lookup_run(tx, key).await)
            .await?;
        if let Some(row) = row.filter(|row| !row.terminal() && !row.fenced()) {
            queued_runs.push(id);
            queued_sessions.extend(row.child.map(|id| id.to_string()));
        }
    }
    Ok((queued_runs, queued_sessions.into_iter().collect()))
}

fn classification_error(reason: &'static str) -> HookError {
    HookError::Ordinary {
        message: format!("native hook barrier classification: {reason}"),
    }
}
