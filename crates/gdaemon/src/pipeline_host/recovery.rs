use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::runs::RunControl;

/// Recover approved continuations through the runtime's shared controller.
pub async fn recover_approval_continuations(
    _pool: &Pool,
    _control: &RunControl,
    _attention: &AttentionStore,
    _created_before: DateTime<Utc>,
) -> Result<(), DomainError> {
    Ok(())
}
