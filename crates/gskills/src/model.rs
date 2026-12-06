use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub struct SkillSummary {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SkillStats {
    pub total: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SkillDetails {
    pub description: String,
    pub metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct SkillUpdate {
    pub description: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryEvent {
    Deleted { skill_id: Uuid },
}
