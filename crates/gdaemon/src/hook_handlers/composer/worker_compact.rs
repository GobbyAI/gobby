use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::SessionSource;
use tokio::time::Instant;
use uuid::Uuid;

use crate::hook_handlers::{
    compaction::{CompactionEffect, CompactionSession, CompactionTarget, CompactionTerminal},
    session_start::{
        materialize::LifecycleRow,
        response::{StartEffect, native::SessionStartRuntime},
    },
};
use crate::lifecycle::{worker_handshake::WorkerChannel, worker_ops::WorkerOps};

pub struct CompactContinuation<'a, C> {
    pub worker: &'a WorkerOps<C>,
    pub deadline: Instant,
}

impl<C: WorkerChannel + Send + 'static> CompactContinuation<'_, C> {
    async fn schedule(
        &self,
        _session: Uuid,
        _machine: Uuid,
        _project: Uuid,
        _source: &str,
        _external_id: &str,
    ) -> Result<(), HandlerError> {
        Err(HandlerError::SeamUnavailable {
            message: "Compact continuation worker adapter is unavailable".into(),
        })
    }
}

pub struct StartRuntime<'a, C> {
    pub continuation: &'a CompactContinuation<'a, C>,
    pub resolve_model: &'a (dyn Fn(SessionSource, &str) -> Option<String> + Sync),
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
        Box::pin(async move { (self.resolve_model)(source, model) })
    }
}

pub struct PostCompactTerminal<'a, C> {
    pub continuation: &'a CompactContinuation<'a, C>,
    pub terminal: &'a dyn CompactionTerminal,
}

impl<C: WorkerChannel + Send + 'static> CompactionTerminal for PostCompactTerminal<'_, C> {
    fn record_submit(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        self.terminal.record_submit(target)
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
