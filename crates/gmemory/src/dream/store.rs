use std::{sync::Arc, time::SystemTime};

use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use serde_json::Value;
use tokio_postgres::{Row, error::SqlState};
use uuid::Uuid;

use super::options;

const ADMISSION_ATTEMPTS: usize = 3;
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
    #[error("memory dream admission did not converge after 3 attempts")]
    AdmissionRace,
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
