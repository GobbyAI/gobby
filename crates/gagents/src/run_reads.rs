//! Ordinary run metadata projections over rows already selected by the owning reader.

use std::time::SystemTime;

use uuid::Uuid;

use crate::runs::{AgentRunRow, RunStatus};

/// List metadata without any raw capture or prompt content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub id: Uuid,
    pub parent_session_id: Uuid,
    pub child_session_id: Option<Uuid>,
    pub status: RunStatus,
    pub created_at: SystemTime,
}

/// Select and project an already-scoped run list.
pub fn select_run_summaries(
    _rows: &[AgentRunRow],
    _status: Option<RunStatus>,
    _limit: usize,
) -> Vec<RunSummary> {
    Vec::new()
}

/// Count statuses over an already-scoped run list.
pub fn count_run_statuses(_rows: &[AgentRunRow]) -> Vec<(RunStatus, usize)> {
    Vec::new()
}
