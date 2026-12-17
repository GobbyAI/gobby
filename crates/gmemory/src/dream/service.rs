use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use super::{Admission, DreamPlanner, DreamRun, DreamStore, DreamStoreError, DreamSweepConfig};

#[derive(Clone, Debug, Default, Serialize)]
pub struct DreamRunRequest {
    pub project_id: Option<Uuid>,
    pub global_only: bool,
    pub include_global: Option<bool>,
    pub dry_run: bool,
    pub skip_consolidation: bool,
    pub memory_type: Option<String>,
    pub full_sweep: bool,
}

pub struct DreamServiceConfig {
    pub include_global_memories: bool,
    pub sweep: DreamSweepConfig,
}

impl Default for DreamServiceConfig {
    fn default() -> Self {
        Self {
            include_global_memories: true,
            sweep: DreamSweepConfig::default(),
        }
    }
}

pub struct MemoryDreamService<P> {
    store: DreamStore,
    _planner: P,
    _config: DreamServiceConfig,
}

impl<P: DreamPlanner> MemoryDreamService<P> {
    pub fn new(pool: Arc<Pool>, planner: P, config: DreamServiceConfig) -> Self {
        Self {
            store: DreamStore::new(pool),
            _planner: planner,
            _config: config,
        }
    }

    pub async fn admit(&self, request: &DreamRunRequest) -> Result<Admission, DreamStoreError> {
        self.store
            .admit(request.project_id, request.dry_run, &json!(request))
            .await
    }

    pub async fn status(&self, id: Uuid) -> Result<Option<DreamRun>, DreamStoreError> {
        self.store.get(id).await
    }

    pub async fn run_all_due_projects(
        &self,
        request: &DreamRunRequest,
    ) -> Result<DreamRun, DreamStoreError> {
        let id = self
            .store
            .start_child(None, request.dry_run, &json!(request))
            .await?;
        self.status(id)
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))
    }

    pub async fn render_report(&self, id: Uuid) -> Result<String, DreamStoreError> {
        self.status(id)
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))?;
        Ok(String::new())
    }
}
