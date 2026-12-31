//! Path attribution for a terminal child checkpoint.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::worktree_checkpoint_admission::CheckpointBoundary;

/// One owner from the live checkout attribution inspection.
pub struct PathOwner {
    pub task: Option<Uuid>,
    pub session: Uuid,
}

/// One path from the held checkout status, with its live owner and stat evidence.
pub struct DirtyPath {
    pub path: String,
    pub owners: Vec<PathOwner>,
    /// The later of the file's modification and inode change times, when present.
    pub last_change: Option<SystemTime>,
}

/// Attribution read for the coordinator or its child on the registered checkout.
pub struct SessionAttribution {
    /// Paths found in this task's ledger for the held, canonical checkout root.
    pub task_paths: BTreeSet<String>,
    /// The child still has an entry for the task in at least one of its three ledgers.
    pub task_attribution_retained: bool,
    pub session_paths: BTreeSet<String>,
}

/// Admit the complete dirty set, including the legacy exception for an unclaimed task whose
/// terminal cleanup cleared the child's task ledgers.
///
/// # Errors
///
/// Returns the MCP refusal with the affected paths, ordered as in the Python service.
pub fn admit(
    boundary: &CheckpointBoundary,
    dirty: &[DirtyPath],
    coordinator: &SessionAttribution,
    child: &SessionAttribution,
) -> Result<BTreeSet<String>, Value> {
    let foreign: BTreeSet<&str> = dirty
        .iter()
        .filter(|path| {
            path.owners.iter().any(|owner| {
                owner.task != Some(boundary.task_id)
                    && !(owner.task.is_none()
                        && (owner.session == boundary.child
                            || owner.session == boundary.coordinator))
            })
        })
        .map(|path| path.path.as_str())
        .collect();
    if !foreign.is_empty() {
        let foreign: Vec<&str> = foreign.into_iter().collect();
        return Err(json!({
            "success": false,
            "error_code": "foreign_attributed_paths",
            "error": format!("Worktree contains foreign-attributed paths: {}", foreign.join(", ")),
            "paths": foreign,
        }));
    }

    let legacy = boundary.task_owner.is_none() && !child.task_attribution_retained;
    let span = boundary.started_at.zip(boundary.completed_at);
    let unattributed: BTreeSet<&str> = dirty
        .iter()
        .filter(|path| {
            !(coordinator.task_paths.contains(&path.path)
                || child.task_paths.contains(&path.path)
                || legacy
                    && (child.session_paths.contains(&path.path)
                        || span
                            .zip(path.last_change)
                            .is_some_and(|((start, end), change)| {
                                start <= change && change <= end
                            })))
        })
        .map(|path| path.path.as_str())
        .collect();
    if !unattributed.is_empty() {
        let unattributed: Vec<&str> = unattributed.into_iter().collect();
        return Err(json!({
            "success": false,
            "error_code": "unattributed_paths",
            "error": format!("Worktree contains unattributed paths: {}", unattributed.join(", ")),
            "paths": unattributed,
        }));
    }
    Ok(dirty.iter().map(|path| path.path.clone()).collect())
}

/// The task-tagged message used for the private-index recovery commit.
#[must_use]
pub fn commit_message(boundary: &CheckpointBoundary) -> String {
    format!(
        "[gobby-#{}] chore: checkpoint terminal agent worktree\n\nAgent-Run: {}",
        boundary.task_seq, boundary.run_id
    )
}
