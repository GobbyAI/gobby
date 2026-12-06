use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::model::{RegistryEvent, SkillDetails, SkillStats, SkillSummary, SkillUpdate};

/// The dormant registry surface used by the storage contract tests.
pub struct Registry {
    _pool: Pool,
    _publish: Box<dyn Fn(RegistryEvent) + Send + Sync>,
}

impl Registry {
    pub fn new(pool: Pool, publish: impl Fn(RegistryEvent) + Send + Sync + 'static) -> Self {
        Self {
            _pool: pool,
            _publish: Box::new(publish),
        }
    }

    pub async fn list(&self, _project: Option<Uuid>) -> Result<Vec<SkillSummary>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn stats(&self, _project: Option<Uuid>) -> Result<SkillStats, DomainError> {
        Ok(SkillStats::default())
    }

    pub async fn delete(&self, _id: Uuid) -> Result<(), DomainError> {
        Ok(())
    }

    pub async fn restore(&self, _id: Uuid) -> Result<(), DomainError> {
        Ok(())
    }

    pub async fn create_installed(&self, _id: Uuid, _name: &str) -> Result<(), DomainError> {
        Ok(())
    }

    pub async fn update(
        &self,
        _id: Uuid,
        request: SkillUpdate,
    ) -> Result<SkillDetails, DomainError> {
        Ok(SkillDetails {
            description: request.description.unwrap_or_default(),
            metadata: request.metadata,
        })
    }
}
