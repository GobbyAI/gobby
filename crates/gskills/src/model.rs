use gobby_core::presence::Presence;
use serde::Deserialize;
use serde_json::{Map, Value};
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

/// One visible skill without its body, for routing and exclusion selectors.
#[derive(Debug, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub internal: bool,
    pub source_type: Option<String>,
    pub metadata: Option<Value>,
}

/// The HTTP update body, Python's `SkillUpdateRequest` fields. A null or absent
/// non-nullable field keeps its column, as in Python. A nullable field keeps its column
/// when absent and clears it when null; Python clears it in both cases.
#[derive(Debug, Default, Deserialize)]
pub struct SkillUpdate {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub version: Presence<String>,
    #[serde(default)]
    pub license: Presence<String>,
    #[serde(default)]
    pub compatibility: Presence<String>,
    #[serde(default)]
    pub allowed_tools: Presence<Vec<String>>,
    #[serde(default)]
    pub metadata: Presence<Map<String, Value>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub always_apply: Option<bool>,
    #[serde(default)]
    pub injection_format: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryEvent {
    Created {
        skill_id: Uuid,
    },
    Updated {
        skill_id: Uuid,
    },
    Deleted {
        skill_id: Uuid,
    },
    /// One bundled synchronization committed. It names no single skill.
    BulkChanged,
}

/// What one committed bundled synchronization did to the registry.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BundledSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub warnings: Vec<String>,
}
