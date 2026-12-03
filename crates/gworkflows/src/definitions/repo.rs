use std::fmt;
use std::future::Future;

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::RuleTriggerEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefinitionsUnavailable;

impl fmt::Display for DefinitionsUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("rule definitions unavailable")
    }
}

impl std::error::Error for DefinitionsUnavailable {}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    pub definition: Value,
}

pub trait RuleDefinitionSource {
    fn revision(&self) -> impl Future<Output = Result<i64, DefinitionsUnavailable>> + Send;

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send;
}

pub struct RuleRepository;

impl RuleRepository {
    pub fn new(_pool: Pool) -> Self {
        Self
    }
}

impl RuleDefinitionSource for RuleRepository {
    async fn revision(&self) -> Result<i64, DefinitionsUnavailable> {
        Ok(0)
    }

    async fn load(
        &self,
        _triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        Ok(Vec::new())
    }
}
