//! The worker turn composer: each turn transition through the native reducer, and the composer
//! ledger's half through the Python worker's composer ops.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};

use super::super::TurnComposer;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

/// The turn composer over the serve pool, the worker's op client and the session status sink.
pub(super) struct WorkerTurnComposer<C> {
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    status: StatusSink,
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTurnComposer<C> {
    pub(super) fn new(pool: Arc<Pool>, ops: WorkerOps<C>, status: StatusSink) -> Self {
        Self { pool, ops, status }
    }

    /// RED stub: every write succeeds and does nothing.
    fn unbuilt<'a, T: Send + 'a>(&'a self, answer: T) -> BoxFut<'a, anyhow::Result<T>> {
        let _ = (&self.pool, &self.ops, &self.status);
        Box::pin(async move { Ok(answer) })
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> TurnComposer for WorkerTurnComposer<C> {
    fn submitted<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn queued_submitted<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn clear_submit<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn open_wait<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn close_wait<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn hold<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn begin<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        self.unbuilt(None)
    }

    fn resume<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
        _tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn end<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _disposition: TurnDisposition,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn enter<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _kind: WaitKind,
        _token: &'a str,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn resolve<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _token: &'a str,
        _resolution: WaitResolution,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.unbuilt(())
    }

    fn generation<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        self.unbuilt(None)
    }
}
