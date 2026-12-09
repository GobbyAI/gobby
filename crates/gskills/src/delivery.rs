//! Stateless delivery projections over already-resolved skill snapshots.

use serde_json::Value;

#[derive(Clone, Copy, Debug)]
pub enum DeliveryTool {
    Entry,
    Reference,
}

/// Documents already admitted by the scoped registry. The delivery projection
/// performs no side effects or package lookup by itself.
#[derive(Clone, Debug)]
pub struct DeliveryDocument {
    pub id: uuid::Uuid,
    pub name: String,
    pub path: Option<String>,
    pub content: String,
    pub metadata: Value,
}

/// Behavior-free projection entry point. The first RED must reach an actual
/// projection assertion; this stub does not read, write, decode or track.
pub fn deliver(
    _documents: &[DeliveryDocument],
    _tool: DeliveryTool,
    _request: &Value,
    _track: impl FnMut(&[String]) -> Result<(), gobby_core::domain_error::DomainError>,
) -> Value {
    Value::Null
}

impl crate::registry::Registry {
    pub async fn delivery_lookup(
        &self,
        _project: Option<uuid::Uuid>,
        _name: &str,
    ) -> Result<Option<crate::model::SkillSummary>, gobby_core::domain_error::DomainError> {
        Ok(None)
    }
}
