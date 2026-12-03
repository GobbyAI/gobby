use std::sync::Arc;

use uuid::Uuid;

use super::{DefinitionsUnavailable, RuleDefinitionBody, RuleDefinitionSource, RuleTriggerEvent};

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    pub body: RuleDefinitionBody,
}

#[derive(Debug, PartialEq)]
pub struct RuleSnapshot {
    pub revision: i64,
    pub rules: Vec<LoadedRule>,
    pub invalid_count: usize,
}

pub struct RuleDefinitionsCache<S> {
    source: S,
}

impl<S: RuleDefinitionSource> RuleDefinitionsCache<S> {
    pub fn new(source: S) -> Self {
        Self { source }
    }

    pub async fn get(
        &self,
        _triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> Result<Arc<RuleSnapshot>, DefinitionsUnavailable> {
        let revision = self.source.revision().await?;
        Ok(Arc::new(RuleSnapshot {
            revision,
            rules: Vec::new(),
            invalid_count: 0,
        }))
    }
}
