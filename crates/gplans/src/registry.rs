use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub struct PlanRecord {
    pub id: Uuid,
    pub project_id: Uuid,
    pub plan_id: String,
    pub plan_path: String,
    pub plan_hash: Option<String>,
    pub plan_kind: String,
    pub state: String,
    pub root_task_ref: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlanReadError {
    #[error("plan ref must not be blank")]
    BlankRef,
    #[error(transparent)]
    Database(#[from] TransactionError),
}

pub async fn get_plan(
    _tx: &Transaction<'_>,
    _plan_id_or_ref: &str,
    _project_id: Option<Uuid>,
) -> Result<Option<PlanRecord>, PlanReadError> {
    Ok(None)
}

pub async fn list_plans(
    _tx: &Transaction<'_>,
    _state: Option<&str>,
    _plan_kind: Option<&str>,
    _project_id: Option<Uuid>,
) -> Result<Vec<PlanRecord>, TransactionError> {
    Ok(Vec::new())
}
