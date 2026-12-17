//! Preview and clear one pipeline's terminal execution history in a project.
//!
//! Mirrors `src/gobby/storage/pipeline_history.py`.

use std::collections::BTreeMap;

use gobby_core::domain_error::DomainError;
use gobby_runtime::pystr;
use tokio_postgres::Row;
use uuid::Uuid;

use super::{ExecutionStore, TxnError, column, validation};

const TERMINAL: [&str; 3] = ["completed", "failed", "cancelled"];

/// The named pipeline's executions plus their in-project descendants, oldest first.
/// `$1` project, `$2` pipeline name.
const HISTORY: &str = "WITH RECURSIVE selected AS (
        SELECT id
        FROM pipeline_executions
        WHERE project_id = $1 AND pipeline_name = $2
        UNION
        SELECT child.id
        FROM pipeline_executions child
        JOIN selected parent ON child.parent_execution_id = parent.id
        WHERE child.project_id = $1
    )
    SELECT pe.id, pe.pipeline_name, pe.status, pe.parent_execution_id
    FROM pipeline_executions pe
    JOIN selected ON selected.id = pe.id
    WHERE pe.project_id = $1
    ORDER BY pe.created_at, pe.id";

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
        let name = history_name(pipeline_name)?;
        let project_id = self.history_project_id()?;
        let rows = self.read(HISTORY, &[&project_id, &name]).await?;
        let mut summary = summarize(&rows, name, project_id)?;
        summary.status = if summary.matching_count == 0 {
            HistoryStatus::Empty
        } else if summary.blocking_count > 0 {
            HistoryStatus::Blocked
        } else {
            HistoryStatus::Preview
        };
        Ok(summary)
    }

    /// Deletes the named pipeline's terminal executions (descendants follow by cascade)
    /// unless any selected execution is still active.
    pub async fn clear_pipeline_execution_history(
        &self,
        pipeline_name: &str,
    ) -> Result<HistorySummary, DomainError> {
        let name = history_name(pipeline_name)?;
        let project_id = self.history_project_id()?;
        let terminal: &[&str] = &TERMINAL;
        self.pool
            .transaction(None, async |txn| {
                // Locking the project row keeps new executions out between the safety
                // check and the cascading delete.
                let project = txn
                    .query_opt(
                        "SELECT id FROM projects WHERE id = $1 FOR UPDATE",
                        &[&project_id],
                    )
                    .await?;
                if project.is_none() {
                    return Err(TxnError(validation(format!(
                        "Project {project_id} not found"
                    ))));
                }
                let rows = txn
                    .query(
                        &format!("{HISTORY} FOR UPDATE OF pe"),
                        &[&project_id, &name],
                    )
                    .await?;
                let mut summary = summarize(&rows, name, project_id).map_err(TxnError)?;
                if summary.blocking_count > 0 {
                    summary.status = HistoryStatus::Blocked;
                    return Ok(summary);
                }
                if summary.matching_count == 0 {
                    summary.status = HistoryStatus::Empty;
                    return Ok(summary);
                }
                let deleted = txn
                    .query(
                        "DELETE FROM pipeline_executions
                         WHERE project_id = $1
                           AND pipeline_name = $2
                           AND status = ANY($3::text[])
                         RETURNING id",
                        &[&project_id, &name, &terminal],
                    )
                    .await?;
                let deleted_count = deleted.len() as i64;
                summary.status = HistoryStatus::Cleared;
                summary.deleted_count = deleted_count;
                summary.deleted_descendant_count = summary.selected_count - deleted_count;
                summary.can_clear = false;
                Ok(summary)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    fn history_project_id(&self) -> Result<Uuid, DomainError> {
        self.project_id.ok_or_else(|| {
            validation("Pipeline execution history cleanup requires a project scope")
        })
    }
}

/// Python's `pipeline_name.strip()`, refused when nothing is left.
fn history_name(pipeline_name: &str) -> Result<&str, DomainError> {
    let name = pystr::strip(pipeline_name);
    if name.is_empty() {
        return Err(validation("pipeline_name must not be empty"));
    }
    Ok(name)
}

/// Python's `_summarize_history`; `status`, `deleted_count` and
/// `deleted_descendant_count` are left for the caller.
fn summarize(
    rows: &[Row],
    pipeline_name: &str,
    project_id: Uuid,
) -> Result<HistorySummary, DomainError> {
    let mut matching_count = 0;
    let mut terminal_count = 0;
    let mut status_counts = BTreeMap::new();
    let mut selected_status_counts = BTreeMap::new();
    let mut blockers = Vec::new();
    for row in rows {
        let id: Uuid = column(row, "id")?;
        let name: String = column(row, "pipeline_name")?;
        let status: String = column(row, "status")?;
        let terminal = TERMINAL.contains(&status.as_str());
        *selected_status_counts.entry(status.clone()).or_insert(0) += 1;
        if name == pipeline_name {
            matching_count += 1;
            if terminal {
                terminal_count += 1;
            }
            *status_counts.entry(status.clone()).or_insert(0) += 1;
        }
        if !terminal {
            blockers.push(HistoryBlocker {
                id,
                pipeline_name: name,
                status,
            });
        }
    }
    let selected_count = rows.len() as i64;
    let blocking_count = blockers.len() as i64;
    Ok(HistorySummary {
        pipeline_name: pipeline_name.to_owned(),
        project_id,
        matching_count,
        terminal_count,
        selected_count,
        descendant_count: selected_count - matching_count,
        status_counts,
        selected_status_counts,
        blocking_count,
        can_clear: terminal_count > 0 && blockers.is_empty(),
        blockers,
        status: HistoryStatus::Preview,
        deleted_count: 0,
        deleted_descendant_count: 0,
    })
}
