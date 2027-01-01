use std::{sync::Arc, time::SystemTime};

use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::{Row, error::SqlState};
use uuid::Uuid;

use super::{decisions::seal_decisions, options};

const ADMISSION_ATTEMPTS: usize = 3;
const PLATFORM_TRUTH_SCOPE: &str = "__gobby_platform__";
const INTERRUPTED_RESTART_ERROR: &str =
    "Interrupted: daemon restarted while the dream run was in progress";
const INTERRUPTED_CANCELLED_ERROR: &str = "Interrupted: dream run cancelled before completion";
pub(super) const RESTART_RESUME_PENDING: &str = "_restart_resume_pending";

pub(super) const RUN_COLUMNS: &str =
    "id, project_id, status, dry_run, options::text AS options, plan::text AS plan,
     summary::text AS summary, checkpoint::text AS checkpoint, error,
     started_at, completed_at, reverted_at, created_at, updated_at";

/// The shared run row. JSON fields retain their Python storage shape.
#[derive(Debug)]
pub struct DreamRun {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub status: String,
    pub dry_run: bool,
    pub options: Value,
    pub plan: Option<Value>,
    pub summary: Option<Value>,
    pub checkpoint: Option<Value>,
    pub error: Option<String>,
    pub started_at: Option<SystemTime>,
    pub completed_at: Option<SystemTime>,
    pub reverted_at: Option<SystemTime>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

/// The holder fields returned by coalescing and conflicting admissions.
#[derive(Debug, PartialEq)]
pub struct ActiveRun {
    pub run_id: Uuid,
    pub scope: String,
    pub options: Value,
    pub phase: Value,
    pub checkpoint: Option<Value>,
}

#[derive(Debug, PartialEq)]
pub enum Admission {
    Admitted(Uuid),
    Resumed(Uuid),
    Coalesced(ActiveRun),
    Conflict(ActiveRun),
}

/// Run outcomes that seal pending decision evidence.
#[derive(Debug, Clone, Copy)]
pub enum RunEnding {
    Completed,
    Partial,
    Failed,
    Interrupted,
}

impl RunEnding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DreamStoreError {
    #[error("memory dream database pool failed")]
    Pool(#[from] PoolError),
    #[error("memory dream transaction failed")]
    Transaction(#[from] TransactionError),
    #[error("memory dream database query failed")]
    Database(#[from] tokio_postgres::Error),
    #[error("memory dream row contained invalid JSON")]
    Json(#[from] serde_json::Error),
    #[error("memory dream planner settings are invalid")]
    InvalidPlannerSettings,
    #[error("memory dream admission did not converge after 3 attempts")]
    AdmissionRace,
    #[error("offset must be nonnegative and limit must be between 1 and 100")]
    InvalidDecisionPage,
    #[error("Unknown Dream run: {0}")]
    UnknownRun(Uuid),
    #[error("Dream run is inactive: {0}")]
    InactiveRun(Uuid),
    #[error("Unknown Dream decision: {0}")]
    UnknownDecision(Uuid),
    #[error("older_than_days must be positive")]
    InvalidRetention,
    #[error("memory dream decision evidence must contain JSON objects")]
    InvalidDecisionEvidence,
    #[error("memory dream decision ordinal exceeds the database integer range")]
    DecisionOrdinalOverflow,
}

/// Access to the existing shared dream tables without activating the family.
pub struct DreamStore {
    pub(super) pool: Arc<Pool>,
}

impl DreamStore {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<DreamRun>, DreamStoreError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM memory_dream_runs WHERE id = $1");
        let row = self.pool.get().await?.query_opt(&sql, &[&id]).await?;
        row.as_ref().map(DreamRun::decode).transpose()
    }

    /// Start a subordinate run without taking the aggregate admission slot.
    pub async fn start_child(
        &self,
        project_id: Option<Uuid>,
        dry_run: bool,
        options: &Value,
    ) -> Result<Uuid, DreamStoreError> {
        self.insert(project_id, dry_run, options, "started").await
    }

    /// Resume an eligible interrupted run or take the sole running slot.
    /// PostgreSQL's partial unique index arbitrates concurrent admissions.
    pub async fn admit(
        &self,
        project_id: Option<Uuid>,
        dry_run: bool,
        options: &Value,
    ) -> Result<Admission, DreamStoreError> {
        let request = options::normalized(options);
        for _ in 0..ADMISSION_ATTEMPTS {
            if let Some(active) = self.active_run().await? {
                let active = active.into_active();
                return Ok(if options::covers(&active.options, &request) {
                    Admission::Coalesced(active)
                } else {
                    Admission::Conflict(active)
                });
            }
            match self.resume_interrupted(&request).await {
                Ok(Some(id)) => return Ok(Admission::Resumed(id)),
                Ok(None) => {}
                Err(error) if is_unique_violation(&error) => continue,
                Err(error) => return Err(error),
            }
            match self.insert(project_id, dry_run, options, "running").await {
                Ok(id) => return Ok(Admission::Admitted(id)),
                Err(error) if is_unique_violation(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(DreamStoreError::AdmissionRace)
    }

    pub async fn save_checkpoint(
        &self,
        id: Uuid,
        checkpoint: &Value,
    ) -> Result<Option<DreamRun>, DreamStoreError> {
        let checkpoint = (!checkpoint.is_null()).then(|| checkpoint.to_string());
        let now = SystemTime::now();
        let sql = format!(
            "UPDATE memory_dream_runs SET checkpoint = $2::text::jsonb, updated_at = $3
             WHERE id = $1 RETURNING {RUN_COLUMNS}"
        );
        self.pool
            .transaction(None, async |tx| {
                let row = tx.query_opt(&sql, &[&id, &checkpoint, &now]).await?;
                row.as_ref().map(DreamRun::decode).transpose()
            })
            .await
    }

    /// Seal evidence and persist a terminal transition in the same transaction.
    pub async fn finish_run(
        &self,
        id: Uuid,
        ending: RunEnding,
        summary: &Value,
        error: Option<&str>,
    ) -> Result<Option<DreamRun>, DreamStoreError> {
        self.finish_run_with_plan(id, ending, summary, None, error)
            .await
    }

    pub(super) async fn finish_run_with_plan(
        &self,
        id: Uuid,
        ending: RunEnding,
        summary: &Value,
        plan: Option<&Value>,
        error: Option<&str>,
    ) -> Result<Option<DreamRun>, DreamStoreError> {
        let now = SystemTime::now();
        self.pool
            .transaction(None, async |tx| {
                let Some(run) = lock_run(tx, id).await? else {
                    return Ok(None);
                };
                if plan.is_some() && !matches!(run.status.as_str(), "started" | "running") {
                    return Err(DreamStoreError::InactiveRun(id));
                }
                finish_run_row(tx, run, ending, (Some(summary), plan), error, now, false)
                    .await
                    .map(Some)
            })
            .await
    }

    /// The startup owner calls this before serving requests or admitting new runs.
    pub async fn reconcile_interrupted_runs(&self) -> Result<Vec<Uuid>, DreamStoreError> {
        self.interrupt_active_runs(false).await
    }

    /// [`Self::reconcile_interrupted_runs`] for daemon recovery: each change also needs a pool
    /// armed with the current write fence, so a daemon that lost its lease changes no run.
    pub(crate) async fn reconcile_orphaned_runs(&self) -> Result<Vec<Uuid>, DreamStoreError> {
        self.interrupt_active_runs(true).await
    }

    pub(super) async fn interrupt_cancelled_run(&self, id: Uuid) -> Result<(), DreamStoreError> {
        let completed_at = SystemTime::now();
        self.pool
            .fenced_transaction(None, async |tx| {
                if interrupt_run(tx, id, completed_at, INTERRUPTED_CANCELLED_ERROR).await? {
                    let children = tx
                        .query(
                            "SELECT id FROM memory_dream_runs
                             WHERE options ->> 'aggregate_run_id' = $1
                               AND status IN ('running', 'started')",
                            &[&id.to_string()],
                        )
                        .await?;
                    for child in children {
                        interrupt_run(
                            tx,
                            child.try_get(0)?,
                            completed_at,
                            INTERRUPTED_CANCELLED_ERROR,
                        )
                        .await?;
                    }
                }
                Ok(())
            })
            .await
    }

    async fn interrupt_active_runs(&self, fenced: bool) -> Result<Vec<Uuid>, DreamStoreError> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT id FROM memory_dream_runs WHERE status IN ('running', 'started')",
                &[],
            )
            .await?;
        let completed_at = SystemTime::now();
        let mut reconciled = Vec::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = row.try_get(0)?;
            let changed = if fenced {
                self.pool
                    .fenced_transaction(None, async |tx| {
                        interrupt_run(tx, id, completed_at, INTERRUPTED_RESTART_ERROR).await
                    })
                    .await?
            } else {
                self.pool
                    .transaction(None, async |tx| {
                        interrupt_run(tx, id, completed_at, INTERRUPTED_RESTART_ERROR).await
                    })
                    .await?
            };
            if changed {
                reconciled.push(id);
            }
        }
        Ok(reconciled)
    }

    /// A missing project selects the platform-wide truth digest.
    pub async fn truth_digest(
        &self,
        project_id: Option<Uuid>,
    ) -> Result<Option<String>, DreamStoreError> {
        let scope = truth_scope(project_id);
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT digest_hash FROM memory_dream_truth_state WHERE project_id = $1",
                &[&scope],
            )
            .await?;
        Ok(row.map(|row| row.try_get(0)).transpose()?)
    }

    pub async fn set_truth_digest(
        &self,
        project_id: Option<Uuid>,
        digest: &str,
    ) -> Result<(), DreamStoreError> {
        let scope = truth_scope(project_id);
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO memory_dream_truth_state (project_id, digest_hash, updated_at)
                     VALUES ($1, $2, now())
                     ON CONFLICT (project_id) DO UPDATE
                     SET digest_hash = EXCLUDED.digest_hash, updated_at = EXCLUDED.updated_at",
                    &[&scope, &digest],
                )
                .await?;
                Ok(())
            })
            .await
    }

    /// Remove aged terminal rows and their dependent evidence by cascade.
    pub async fn prune_runs(&self, older_than_days: i32) -> Result<u64, DreamStoreError> {
        self.prune_run_history(older_than_days, None).await
    }

    /// Prune terminal history using the admitted native attempt's clock and write fence.
    pub async fn prune_runs_at(
        &self,
        older_than_days: i32,
        anchor: SystemTime,
    ) -> Result<u64, DreamStoreError> {
        self.prune_run_history(older_than_days, Some(anchor)).await
    }

    async fn prune_run_history(
        &self,
        older_than_days: i32,
        anchor: Option<SystemTime>,
    ) -> Result<u64, DreamStoreError> {
        if older_than_days <= 0 {
            return Err(DreamStoreError::InvalidRetention);
        }
        let days = f64::from(older_than_days);
        let prune = async |tx: &Transaction<'_>| {
            Ok(tx
                .execute(
                    "DELETE FROM memory_dream_runs WHERE status IN (
                         'completed', 'failed', 'interrupted', 'partial',
                         'reverted', 'revert_failed', 'revert_forfeited'
                     ) AND created_at < COALESCE($2::timestamptz, now())
                         - ($1::double precision * interval '1 day')",
                    &[&days, &anchor],
                )
                .await?)
        };
        if anchor.is_some() {
            self.pool.fenced_transaction(None, prune).await
        } else {
            self.pool.transaction(None, prune).await
        }
    }

    async fn active_run(&self) -> Result<Option<DreamRun>, DreamStoreError> {
        let sql =
            format!("SELECT {RUN_COLUMNS} FROM memory_dream_runs WHERE status = 'running' LIMIT 1");
        let row = self.pool.get().await?.query_opt(&sql, &[]).await?;
        row.as_ref().map(DreamRun::decode).transpose()
    }

    async fn insert(
        &self,
        project_id: Option<Uuid>,
        dry_run: bool,
        options: &Value,
        status: &str,
    ) -> Result<Uuid, DreamStoreError> {
        let id = Uuid::new_v4();
        let options = options.to_string();
        let started_at = SystemTime::now();
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO memory_dream_runs (id, project_id, status, dry_run, options, started_at)
                     VALUES ($1, $2, $3, $4, $5::text::jsonb, $6)",
                    &[&id, &project_id, &status, &dry_run, &options, &started_at],
                )
                .await?;
                Ok(id)
            })
            .await
    }

    async fn resume_interrupted(&self, request: &Value) -> Result<Option<Uuid>, DreamStoreError> {
        self.pool
            .transaction(None, async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT id, options::text AS options FROM memory_dream_runs
                         WHERE status = 'interrupted' AND options ->> $1::text = 'true'
                         ORDER BY updated_at DESC LIMIT 1 FOR UPDATE",
                        &[&RESTART_RESUME_PENDING],
                    )
                    .await?;
                let Some(row) = row else { return Ok(None) };
                let options = decode_json(&row, "options")?.unwrap_or(Value::Null);
                if !options::covers(&options::normalized(&options), request) {
                    return Ok(None);
                }
                let id: Uuid = row.try_get("id")?;
                let now = SystemTime::now();
                tx.execute(
                    "UPDATE memory_dream_runs
                     SET status = 'running', options = options - $2::text, error = NULL,
                         completed_at = NULL, updated_at = $3
                     WHERE id = $1 AND status = 'interrupted'",
                    &[&id, &RESTART_RESUME_PENDING, &now],
                )
                .await?;
                Ok(Some(id))
            })
            .await
    }
}

fn truth_scope(project_id: Option<Uuid>) -> String {
    project_id.map_or_else(|| PLATFORM_TRUTH_SCOPE.to_owned(), |id| id.to_string())
}

/// Interrupt one run if it is still active, and answer whether it was.
async fn interrupt_run(
    tx: &Transaction<'_>,
    id: Uuid,
    completed_at: SystemTime,
    reason: &str,
) -> Result<bool, DreamStoreError> {
    let Some(run) = lock_run(tx, id).await? else {
        return Ok(false);
    };
    if !matches!(run.status.as_str(), "running" | "started") {
        return Ok(false);
    }
    let restart_pending =
        run.status == "running" && run.options["aggregate"] == true && !run.dry_run;
    finish_run_row(
        tx,
        run,
        RunEnding::Interrupted,
        (None, None),
        Some(reason),
        completed_at,
        restart_pending,
    )
    .await?;
    Ok(true)
}

async fn lock_run(tx: &Transaction<'_>, id: Uuid) -> Result<Option<DreamRun>, DreamStoreError> {
    let sql = format!("SELECT {RUN_COLUMNS} FROM memory_dream_runs WHERE id = $1 FOR UPDATE");
    let row = tx.query_opt(&sql, &[&id]).await?;
    row.as_ref().map(DreamRun::decode).transpose()
}

async fn finish_run_row(
    tx: &Transaction<'_>,
    mut run: DreamRun,
    ending: RunEnding,
    (summary, plan): (Option<&Value>, Option<&Value>),
    error: Option<&str>,
    completed_at: SystemTime,
    restart_pending: bool,
) -> Result<DreamRun, DreamStoreError> {
    let evidence = seal_decisions(tx, run.id).await?;
    let summary = match evidence {
        Some(evidence) => {
            let mut merged = match run.summary.take() {
                Some(Value::Object(previous)) => previous,
                Some(previous) if options::truthy(&previous) => {
                    return Err(DreamStoreError::InvalidDecisionEvidence);
                }
                _ => Default::default(),
            };
            match summary {
                Some(Value::Object(supplied)) => merged.extend(supplied.clone()),
                Some(supplied) if options::truthy(supplied) => {
                    return Err(DreamStoreError::InvalidDecisionEvidence);
                }
                _ => {}
            }
            merged.extend(evidence);
            Some(Value::Object(merged))
        }
        None => summary.cloned(),
    };
    let replace_summary = summary.is_some();
    let summary = summary
        .filter(|value| !value.is_null())
        .map(|value| value.to_string());
    let plan = plan.map(Value::to_string);
    let options = restart_pending.then(|| {
        // This flag is set only for a run whose stored options contain aggregate: true.
        run.options[RESTART_RESUME_PENDING] = Value::Bool(true);
        run.options.to_string()
    });
    let updated_at = SystemTime::now();
    let sql = format!(
        "UPDATE memory_dream_runs SET status = $2, completed_at = $3, error = $4,
             summary = CASE WHEN $5 THEN $6::text::jsonb ELSE summary END,
             options = COALESCE($7::text::jsonb, options), updated_at = $8,
             plan = COALESCE($9::text::jsonb, plan)
         WHERE id = $1 RETURNING {RUN_COLUMNS}"
    );
    let row = tx
        .query_one(
            &sql,
            &[
                &run.id,
                &ending.as_str(),
                &completed_at,
                &error,
                &replace_summary,
                &summary,
                &options,
                &updated_at,
                &plan,
            ],
        )
        .await?;
    DreamRun::decode(&row)
}

impl DreamRun {
    pub(super) fn decode(row: &Row) -> Result<Self, DreamStoreError> {
        Ok(Self {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            status: row.try_get("status")?,
            dry_run: row.try_get("dry_run")?,
            options: decode_json(row, "options")?.unwrap_or(Value::Null),
            plan: decode_json(row, "plan")?,
            summary: decode_json(row, "summary")?,
            checkpoint: decode_json(row, "checkpoint")?,
            error: row.try_get("error")?,
            started_at: row.try_get("started_at")?,
            completed_at: row.try_get("completed_at")?,
            reverted_at: row.try_get("reverted_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    fn into_active(self) -> ActiveRun {
        let options = options::normalized(&self.options);
        let phase = self
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.get("phase"))
            .filter(|phase| options::truthy(phase))
            .cloned()
            .unwrap_or(Value::String(self.status));
        ActiveRun {
            run_id: self.id,
            scope: options::scope(&options),
            options,
            phase,
            checkpoint: self.checkpoint,
        }
    }
}

fn decode_json(row: &Row, column: &str) -> Result<Option<Value>, DreamStoreError> {
    let Some(raw) = row.try_get::<_, Option<&str>>(column)? else {
        return Ok(None);
    };
    let value = serde_json::from_str(raw)?;
    // Older rows can contain a string encoding a second JSON value.
    let value = match value {
        Value::String(ref text) => serde_json::from_str(text).unwrap_or(value),
        value => value,
    };
    Ok((!value.is_null()).then_some(value))
}

fn is_unique_violation(error: &DreamStoreError) -> bool {
    matches!(
        error,
        DreamStoreError::Transaction(TransactionError::Server(error))
            if error.code() == Some(&SqlState::UNIQUE_VIOLATION)
    )
}
