use std::time::Duration;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::SessionSource;
use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

use crate::hook_handlers::{
    compaction::{CompactionEffect, CompactionSession, CompactionTarget, CompactionTerminal},
    session_start::{
        materialize::LifecycleRow,
        response::{
            StartEffect, native::SessionStartRuntime, reported_model::resolve_reported_model,
        },
    },
};
use crate::lifecycle::{worker_handshake::WorkerChannel, worker_ops::WorkerOps};

pub struct CompactContinuation<'a, C> {
    pub pool: &'a Pool,
    pub worker: &'a WorkerOps<C>,
    pub deadline: Instant,
}

#[cfg(test)]
pub(crate) async fn schedule_for_worker_test<C: WorkerChannel + Send + 'static>(
    pool: &Pool,
    worker: &WorkerOps<C>,
) -> Result<(), HandlerError> {
    CompactContinuation {
        pool,
        worker,
        deadline: Instant::now() + Duration::from_secs(5),
    }
    .schedule(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        Uuid::from_u128(3),
        "fixture-provider",
        "fixture-session",
    )
    .await
}

impl<C: WorkerChannel + Send + 'static> CompactContinuation<'_, C> {
    async fn schedule(
        &self,
        session: Uuid,
        machine: Uuid,
        project: Uuid,
        source: &str,
        external_id: &str,
    ) -> Result<(), HandlerError> {
        let deadline = self.deadline.min(Instant::now() + Duration::from_secs(5));
        let unavailable = || HandlerError::SeamUnavailable {
            message: "Compact continuation worker did not confirm its result".into(),
        };
        let result = self
            .worker
            .under_lease(self.pool)
            .current()
            .ok_or_else(unavailable)?
            .invoke_bounded_with_place(
                "consume_and_schedule_handoff_compact_continuation",
                json!({
                    "session_id": session,
                    "machine_id": machine,
                    "project_id": project,
                    "source": source,
                    "external_id": external_id,
                }),
                deadline,
            )
            .await
            .map_err(|_| unavailable())?;
        result
            .get("scheduled")
            .and_then(serde_json::Value::as_bool)
            .map(|_| ())
            .ok_or_else(unavailable)
    }
}

/// The hub's source-specific catalog, shared by SessionStart and model observations.
pub struct CatalogModels<'a>(pub &'a Pool);

impl SessionStartRuntime for CatalogModels<'_> {
    fn schedule_compact_continuation<'a>(&'a self, _row: &'a LifecycleRow) -> StartEffect<'a> {
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "the compact continuation is unbound".into(),
            })
        })
    }

    fn resolve_model<'a>(
        &'a self,
        source: SessionSource,
        model: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        Box::pin(resolve_reported_model(self.0, source, model))
    }
}

pub struct StartRuntime<'a, C> {
    pub continuation: &'a CompactContinuation<'a, C>,
    pub models: CatalogModels<'a>,
}

impl<C: WorkerChannel + Send + 'static> SessionStartRuntime for StartRuntime<'_, C> {
    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        let identity = &row.identity;
        Box::pin(self.continuation.schedule(
            identity.id,
            identity.machine_id,
            identity.project_id,
            identity.source.as_str(),
            &identity.external_id,
        ))
    }

    fn resolve_model<'a>(
        &'a self,
        source: SessionSource,
        model: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        self.models.resolve_model(source, model)
    }
}

pub struct PostCompactTerminal<'a, C> {
    pub continuation: &'a CompactContinuation<'a, C>,
    pub terminal: &'a dyn CompactionTerminal,
}

impl<C: WorkerChannel + Send + 'static> CompactionTerminal for PostCompactTerminal<'_, C> {
    fn record_submit(
        &self,
        target: CompactionTarget,
        at: chrono::DateTime<chrono::Utc>,
    ) -> CompactionEffect<'_> {
        self.terminal.record_submit(target, at)
    }

    fn watch_codex_compact(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        self.terminal.watch_codex_compact(target)
    }

    fn notify_compact_boundary<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        self.terminal.notify_compact_boundary(target, session)
    }

    fn continue_handoff<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(self.continuation.schedule(
            session.id,
            target.scope.machine_id,
            target.scope.project_id,
            &session.source,
            &session.external_id,
        ))
    }
}
