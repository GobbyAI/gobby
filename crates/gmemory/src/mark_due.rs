//! Write mark-due: after a write creates or reactivates a memory, wake older related memories
//! in the same scope for the next dream sweep.
//!
//! Port of `schedule_write_mark_due` (src/gobby/memory/services/lifecycle.py:177-253). The
//! handle is an optional family extension: a family without one wakes nothing.

use std::{sync::Arc, time::SystemTime};

use chrono::DateTime;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, watch},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::dream::{
    DreamScope, DreamStore, DreamSweepConfig, DreamVectors, RelatedFailure, related_older,
};

/// Python's `WRITE_MARK_DUE_MAX_CONCURRENCY`: at most two wakes search at once.
const MAX_CONCURRENCY: usize = 2;

/// The settings Python reads for write mark-due.
#[derive(Clone)]
pub struct MarkDueConfig {
    /// Python's `memory.dream.write_supersession_mark_due_enabled`.
    pub enabled: bool,
    /// The related-evidence settings the dream sweep also uses.
    pub sweep: DreamSweepConfig,
}

/// What a write did to the memory it names. Only these two outcomes wake anything.
#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Created,
    Reactivated,
}

/// The written memory a wake searches from. Every field comes from the written row.
pub(crate) struct Wake {
    id: Uuid,
    /// `None` for a global memory.
    project: Option<Uuid>,
    content: String,
    /// `created_at` for a created memory, `updated_at` for a reactivated one.
    anchor: SystemTime,
}

impl Wake {
    /// Read a wake from a stored memory record. A record missing a field wakes nothing.
    pub(crate) fn from_record(record: &Value, outcome: Outcome) -> Option<Self> {
        let stamp = match outcome {
            Outcome::Created => "created_at",
            Outcome::Reactivated => "updated_at",
        };
        let project = if record["is_global"].as_bool()? {
            None
        } else {
            Some(Uuid::parse_str(record["project_id"].as_str()?).ok()?)
        };
        Some(Self {
            id: Uuid::parse_str(record["id"].as_str()?).ok()?,
            project,
            content: record["content"].as_str()?.to_owned(),
            anchor: DateTime::parse_from_rfc3339(record[stamp].as_str()?)
                .ok()?
                .into(),
        })
    }
}

/// A wake read from a written row, to start once the write's projection has run, as Python
/// schedules after `reconcile_memory_indices`.
pub(crate) struct Scheduled {
    pub(crate) handle: Arc<MarkDue>,
    pub(crate) wake: Wake,
}

impl Scheduled {
    pub(crate) fn start(self) -> Option<JoinHandle<()>> {
        self.handle.schedule(self.wake)
    }
}

/// Schedules write mark-due in the background and lets a caller wait for it.
pub struct MarkDue {
    store: DreamStore,
    pool: Arc<Pool>,
    vectors: Option<Arc<dyn DreamVectors + Send + Sync>>,
    config: MarkDueConfig,
    permits: Semaphore,
    /// Wakes scheduled and not yet finished.
    pending: watch::Sender<usize>,
}

impl MarkDue {
    pub fn new(
        pool: Arc<Pool>,
        vectors: Option<Arc<dyn DreamVectors + Send + Sync>>,
        config: MarkDueConfig,
    ) -> Self {
        Self {
            store: DreamStore::new(Arc::clone(&pool)),
            pool,
            vectors,
            config,
            permits: Semaphore::new(MAX_CONCURRENCY),
            pending: watch::Sender::new(0),
        }
    }

    /// Wait until every scheduled wake has finished.
    pub async fn drain(&self) {
        let mut pending = self.pending.subscribe();
        // The sender lives in `self`, so the channel cannot close while this waits.
        let _ = pending.wait_for(|count| *count == 0).await;
    }

    /// Start a wake in the background, as Python's `asyncio.create_task` does. Nothing starts
    /// when write mark-due is off.
    fn schedule(self: &Arc<Self>, wake: Wake) -> Option<JoinHandle<()>> {
        if !self.config.enabled {
            return None;
        }
        // Counted before the spawn, so a drain after the write's reply always sees it.
        self.pending.send_modify(|count| *count += 1);
        let guard = Pending(Arc::clone(self));
        Some(tokio::spawn(FenceCapture::carry(async move {
            let handle = &guard.0;
            let _permit = handle.permits.acquire().await;
            if let Err(failure) = handle.wake(&wake).await {
                log::warn!("{}", failure_line(wake.id, &failure));
            }
        })))
    }

    async fn wake(&self, wake: &Wake) -> Result<(), Failure> {
        let scope = wake.project.map_or(DreamScope::Global, DreamScope::Project);
        let vectors = self
            .vectors
            .as_deref()
            .map(|vectors| vectors as &dyn DreamVectors);
        let related = related_older(
            &self.store,
            (wake.id, &wake.content),
            wake.anchor,
            scope,
            &self.config.sweep,
            vectors,
        )
        .await
        .map_err(Failure::Related)?;
        if !related.is_empty() {
            mark(&self.pool, &related, wake.project)
                .await
                .map_err(|_| Failure::Other)?;
        }
        Ok(())
    }
}

/// Lowers the pending count when a wake ends, however it ends.
struct Pending(Arc<MarkDue>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.pending.send_modify(|count| *count -= 1);
    }
}

/// Port of `mark_memories_due` (src/gobby/storage/memories_dreams.py:17): only live rows whose
/// scope still matches the written memory's are marked.
async fn mark(pool: &Pool, ids: &[Uuid], project: Option<Uuid>) -> Result<u64, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "UPDATE memories SET last_dreamed_at = NULL, dream_due_version = dream_due_version + 1
             WHERE id = ANY($1) AND deleted_at IS NULL
               AND CASE WHEN $2::uuid IS NULL THEN is_global IS TRUE
                        ELSE project_id = $2::uuid AND is_global IS FALSE END",
            &[&ids, &project],
        )
        .await
    })
    .await
}

/// Why a wake ended without marking.
enum Failure {
    Related(RelatedFailure),
    /// Python's catch-all. Its line carries the memory ID alone.
    Other,
}

/// Python's three warning lines (lifecycle.py:225-245). They carry IDs, channel names and
/// counts, never memory text or error text.
fn failure_line(id: Uuid, failure: &Failure) -> String {
    match failure {
        Failure::Related(RelatedFailure::Channel {
            channel,
            attempts,
            detail,
        }) => format!(
            "Background related-memory mark-due failed for {id}: channel={channel} \
             attempts={attempts} detail={detail}"
        ),
        // One wake gathers one unit, which Python numbers 1.
        Failure::Related(RelatedFailure::PhaseTimeout { seconds }) => format!(
            "Background related-memory mark-due failed for {id}: related-evidence unit 1 \
             exceeded the {seconds:.0}s evidence-phase budget"
        ),
        Failure::Other => format!("Background related-memory mark-due failed for {id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fence_mark() {
        use crate::fence_tests::{Fixture, PROJECT, SOURCE};
        let fixture = Fixture::new().await;
        let version = fixture
            .check(
                "SELECT dream_due_version::text FROM memories WHERE content = 'Source'",
                async || {
                    let _ = mark(&fixture.pool, &[SOURCE], Some(PROJECT)).await;
                },
            )
            .await;
        assert_eq!(version, "1");
    }

    const ID: &str = "3a4d0e00-0000-4000-8000-0000000000d1";

    #[test]
    fn failure_lines_match_python() {
        let id = Uuid::parse_str(ID).expect("id");
        let line = |failure| failure_line(id, &failure);
        assert_eq!(
            line(Failure::Related(RelatedFailure::Channel {
                channel: "vector",
                attempts: 0,
                detail: "no vector store configured".into(),
            })),
            format!(
                "Background related-memory mark-due failed for {ID}: channel=vector attempts=0 \
                 detail=no vector store configured"
            )
        );
        assert_eq!(
            line(Failure::Related(RelatedFailure::PhaseTimeout {
                seconds: 90.0
            })),
            format!(
                "Background related-memory mark-due failed for {ID}: related-evidence unit 1 \
                 exceeded the 90s evidence-phase budget"
            )
        );
        assert_eq!(
            line(Failure::Other),
            format!("Background related-memory mark-due failed for {ID}")
        );
    }

    #[test]
    fn wake_reads_its_anchor_and_scope_from_the_written_row() {
        let project = "3a4d0e00-0000-4000-8000-0000000000d2";
        let record = serde_json::json!({
            "id": ID,
            "project_id": project,
            "is_global": false,
            "content": "mkalpha",
            "created_at": "2026-03-01T00:00:00+00:00",
            "updated_at": "2026-05-01T12:30:00.5+00:00",
        });
        let stamp = |text| SystemTime::from(DateTime::parse_from_rfc3339(text).expect("stamp"));
        let created = Wake::from_record(&record, Outcome::Created).expect("created wake");
        assert_eq!(created.anchor, stamp("2026-03-01T00:00:00+00:00"));
        assert_eq!(created.project, Uuid::parse_str(project).ok());
        let reactivated = Wake::from_record(&record, Outcome::Reactivated).expect("reactivated");
        assert_eq!(reactivated.anchor, stamp("2026-05-01T12:30:00.5+00:00"));
        let mut global = record.clone();
        global["is_global"] = true.into();
        assert_eq!(
            Wake::from_record(&global, Outcome::Created).map(|wake| wake.project),
            Some(None)
        );
    }
}
