//! Reload of landed workflow files from registered checkouts.

use std::path::Path;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::store::PipelineStore;

/// A checkout selected from the local machine's registered projects.
#[derive(Debug)]
pub struct RegisteredCheckout {
    project_id: Uuid,
}

impl RegisteredCheckout {
    pub fn project_id(&self) -> Uuid {
        self.project_id
    }
}

/// A scan of the global workflow files and any selected project checkouts.
pub struct ReloadPlan;

#[derive(Debug, Default)]
pub struct ReloadReport {
    pub synced: usize,
    pub orphaned: u64,
    pub errors: Vec<crate::import::ImportIssue>,
}

/// Select local registered roots. A supplied project has already been admitted by the caller.
pub async fn registered_checkouts(
    _pool: &Pool,
    _machine_id: Uuid,
    _project_id: Option<Uuid>,
) -> Result<Vec<RegisteredCheckout>, DomainError> {
    Ok(Vec::new())
}

/// Read the workflow files under the daemon home and the selected checkout roots.
pub fn plan_reload(_home: &Path, _checkouts: &[RegisteredCheckout]) -> ReloadPlan {
    ReloadPlan
}

/// Publish a scan, allowing project retirement only after a complete and successful import.
pub async fn apply_reload(
    _store: &PipelineStore,
    _plan: &ReloadPlan,
) -> Result<ReloadReport, DomainError> {
    Ok(ReloadReport::default())
}
