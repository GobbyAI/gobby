use std::time::SystemTime;

use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum DreamAction {
    Keep,
    Review,
    Delete,
    Refresh {
        content: String,
        tags: Option<Vec<String>>,
    },
    Promote,
}

#[derive(Debug, Clone)]
pub struct PlannedAction {
    pub memory_id: Uuid,
    pub project_id: Uuid,
    pub is_global: bool,
    pub updated_at: SystemTime,
    pub due_version: i64,
    pub action: DreamAction,
    pub decision_id: Option<Uuid>,
}
