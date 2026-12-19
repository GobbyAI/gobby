//! The claimed task context a compacted session gets back.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_ingress::handlers::responses::{ClaimedTaskInfo, build_claimed_task_context};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};

use crate::hook_handlers::compaction::CompactionEffect;
use crate::hook_handlers::composer::compaction_ports::CompactTaskContext;

pub(super) struct ClaimedTasks {
    pub(super) pool: Arc<Pool>,
}

impl CompactTaskContext for ClaimedTasks {
    /// The tasks `row` claims now in its own project.
    fn current_context<'a>(&'a self, row: &'a SessionRow) -> CompactionEffect<'a, Option<String>> {
        Box::pin(async move {
            let (project, session) = (row.project_id.to_string(), row.id.to_string());
            let mut client = self.pool.get().await.map_err(|_| unavailable())?;
            let page = list_tasks_snapshot(
                &mut client,
                &ListFilters {
                    project: Some(&project),
                    owner: Some(&session),
                    ..ListFilters::default()
                },
                50,
                0,
            )
            .await
            .map_err(|_| unavailable())?;
            let tasks: Vec<_> = page
                .rows
                .iter()
                .filter_map(|(task, _)| {
                    Some(ClaimedTaskInfo {
                        reference: task.get("ref")?.as_str()?,
                        title: task.get("title")?.as_str()?,
                        status: if task["state"]["is_closed"] == true {
                            "closed"
                        } else if task["state"]["is_escalated"] == true {
                            "escalated"
                        } else {
                            "ready"
                        },
                    })
                })
                .collect();
            Ok(build_claimed_task_context(&tasks, false))
        })
    }
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "The compacted session's claimed tasks are unavailable".into(),
    }
}
