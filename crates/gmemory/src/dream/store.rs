use std::{sync::Arc, time::SystemTime};

use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use serde_json::Value;
use uuid::Uuid;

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
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("memory dream admission did not converge after 3 attempts")]
    AdmissionRace,
}

/// Access to the existing shared dream tables without activating the family.
pub struct DreamStore {
    _pool: Arc<Pool>,
}

// These default outcomes let the tests exercise the new interface before it
// accesses the shared tables.
impl DreamStore {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { _pool: pool }
    }

    pub async fn get(&self, _id: Uuid) -> Result<Option<DreamRun>, DreamStoreError> {
        Ok(None)
    }

    pub async fn start_child(
        &self,
        _project_id: Option<Uuid>,
        _dry_run: bool,
        _options: &Value,
    ) -> Result<Uuid, DreamStoreError> {
        Ok(Uuid::nil())
    }

    pub async fn admit(
        &self,
        _project_id: Option<Uuid>,
        _dry_run: bool,
        _options: &Value,
    ) -> Result<Admission, DreamStoreError> {
        Err(DreamStoreError::AdmissionRace)
    }

    pub async fn save_checkpoint(
        &self,
        _id: Uuid,
        _checkpoint: &Value,
    ) -> Result<Option<DreamRun>, DreamStoreError> {
        Ok(None)
    }
}
