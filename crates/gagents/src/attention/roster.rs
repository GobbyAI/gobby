use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::{AttentionSnapshot, AttentionStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RosterScope {
    AllProjects,
    Project(Uuid),
}

#[derive(Debug)]
pub struct AttentionRoster {
    pub snapshot: AttentionSnapshot,
    pub entries: Vec<RosterEntry>,
}

#[derive(Debug)]
pub struct RosterEntry {
    pub entry_id: String,
    pub project_id: Uuid,
    pub run_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub parent_session_id: Option<Uuid>,
    pub lifecycle_status: String,
    pub definition: Option<String>,
    pub status_line: Option<String>,
    pub task: Option<RosterTask>,
    pub terminal_id: Option<Uuid>,
}

#[derive(Debug)]
pub struct RosterTask {
    pub id: Uuid,
    pub claimed: bool,
}

impl AttentionStore {
    pub async fn roster(&self, _scope: RosterScope) -> Result<AttentionRoster, DomainError> {
        Ok(AttentionRoster {
            snapshot: self.snapshot().await?,
            entries: Vec::new(),
        })
    }
}
