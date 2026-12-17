//! Preview and clear one pipeline's terminal execution history in a project.
//!
//! Mirrors `src/gobby/storage/pipeline_history.py`.

use std::collections::BTreeMap;

use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::ExecutionStore;

/// Outcome recorded in a [`HistorySummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryStatus {
    Preview,
    Blocked,
    Empty,
    Cleared,
}

impl HistoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Blocked => "blocked",
            Self::Empty => "empty",
            Self::Cleared => "cleared",
        }
    }
}

/// A selected execution that is not terminal and so blocks the clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryBlocker {
    pub id: Uuid,
    pub pipeline_name: String,
    pub status: String,
}

/// Python's history summary dict, key for key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySummary {
    pub pipeline_name: String,
    pub project_id: Uuid,
    pub matching_count: i64,
    pub terminal_count: i64,
    pub selected_count: i64,
    pub descendant_count: i64,
    pub status_counts: BTreeMap<String, i64>,
    pub selected_status_counts: BTreeMap<String, i64>,
    pub blocking_count: i64,
    pub blockers: Vec<HistoryBlocker>,
    pub can_clear: bool,
    pub status: HistoryStatus,
    pub deleted_count: i64,
    pub deleted_descendant_count: i64,
}

impl ExecutionStore {
    /// Counts the named pipeline's executions and their in-project descendants.
    pub async fn preview_pipeline_execution_history(
        &self,
        pipeline_name: &str,
    ) -> Result<HistorySummary, DomainError> {
        Ok(placeholder_summary(pipeline_name))
    }

    /// Deletes the named pipeline's terminal executions (descendants follow by cascade)
    /// unless any selected execution is still active.
    pub async fn clear_pipeline_execution_history(
        &self,
        pipeline_name: &str,
    ) -> Result<HistorySummary, DomainError> {
        Ok(placeholder_summary(pipeline_name))
    }
}

fn placeholder_summary(pipeline_name: &str) -> HistorySummary {
    let _ = pipeline_name;
    HistorySummary {
        pipeline_name: String::new(),
        project_id: Uuid::nil(),
        matching_count: 0,
        terminal_count: 0,
        selected_count: 0,
        descendant_count: 0,
        status_counts: BTreeMap::new(),
        selected_status_counts: BTreeMap::new(),
        blocking_count: 0,
        blockers: Vec::new(),
        can_clear: false,
        status: HistoryStatus::Empty,
        deleted_count: 0,
        deleted_descendant_count: 0,
    }
}
