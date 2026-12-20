//! The claimed task context a compacted session gets back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::handlers::responses::{ClaimedTaskInfo, build_claimed_task_context};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};
use gobby_workflows::engine::driver::SessionBinding;
use gobby_workflows::engine::native_driver::{ClaimMerge, DriverStore, HubDriverStore};
use gobby_workflows::engine::observers::tdd_skill_from_config;
use serde_json::Map;
use tokio::sync::watch;

use crate::hook_handlers::compaction::CompactionEffect;
use crate::hook_handlers::composer::compaction_ports::CompactTaskContext;

/// The merge starts no attempt and writes nothing once this has passed.
const REPAIR_CUTOFF: Duration = Duration::from_secs(2);

/// The hook waits at most this long for the claim cache repair. The merge can run past its cutoff,
/// because its server timeouts apply to each statement; the margin lets it roll back and free its
/// locks before the hook writes the session's variables again.
const REPAIR_BOUND: Duration = Duration::from_secs(3);

pub(super) struct ClaimedTasks {
    pub(super) pool: Arc<Pool>,
    pub(super) config: watch::Receiver<ConfigEpoch>,
}

impl ClaimedTasks {
    /// Rewrites `row`'s cached claims when they differ from its live ones. Best effort.
    async fn repair_cache(&self, row: &SessionRow) {
        let now = Instant::now();
        let tdd_skill = tdd_skill_from_config(&self.config.borrow().active_values);
        let claims = ClaimMerge {
            reconcile: true,
            keep_matching: true,
            deadline: Some(now + REPAIR_CUTOFF),
            tdd_skill,
            binding: Some(SessionBinding {
                session_id: row.id,
                machine_id: row.machine_id,
                project_id: row.project_id,
                source: row.source.clone(),
                external_id: row.external_id.clone(),
                agent_matches: false,
            }),
            ..ClaimMerge::default()
        };
        let store = HubDriverStore::new(&self.pool);
        let changes = Map::new();
        let repair = store.merge(row.id, &changes, &claims);
        let repaired = tokio::time::timeout_at((now + REPAIR_BOUND).into(), repair).await;
        if !matches!(repaired, Ok(Ok(_))) {
            tracing::warn!(session = %row.id, "could not repair the claimed task cache");
        }
    }
}

impl CompactTaskContext for ClaimedTasks {
    /// The tasks `row` claims now in its own project, with its claim cache repaired to match.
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
            drop(client);
            self.repair_cache(row).await;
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
