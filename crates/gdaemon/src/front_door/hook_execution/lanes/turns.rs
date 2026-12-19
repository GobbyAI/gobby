//! The turn reducer lane: the turn composer. Unbound: every write succeeds and calls nothing,
//! and no generation is read, as the door does today.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};

use super::{LaneHandles, TurnComposer};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

pub(super) fn composer(_handles: &LaneHandles) -> Arc<dyn TurnComposer> {
    Arc::new(UnboundTurnComposer)
}

struct UnboundTurnComposer;

fn done<'a>() -> BoxFut<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
}

impl TurnComposer for UnboundTurnComposer {
    fn submitted<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn queued_submitted<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn clear_submit<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn open_wait<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn close_wait<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn hold<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn begin<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        Box::pin(async { Ok(None) })
    }

    fn resume<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
        _tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn end<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _disposition: TurnDisposition,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn enter<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _kind: WaitKind,
        _token: &'a str,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn resolve<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
        _token: &'a str,
        _resolution: WaitResolution,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        done()
    }

    fn generation<'a>(
        &'a self,
        _binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }
}
