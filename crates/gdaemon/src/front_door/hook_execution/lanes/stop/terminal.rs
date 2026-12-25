//! The stop runtime's terminal: the lanes' turn composer and worker handoff, and the queued prompt
//! the admitted session's own transcript holds.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use gobby_agents::turn::QueuedPromptObservation;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{HookEvent, WaitResolution};
use tokio::sync::watch;
use uuid::Uuid;

use super::super::{LaneHandles, TurnComposer, WorkerHandoff};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::stop_ports::StopTerminal;

pub(super) struct LaneStopTerminal {
    turns: Arc<dyn TurnComposer>,
    worker_handoff: Arc<dyn WorkerHandoff>,
    pool: Arc<Pool>,
    status: StatusSink,
    transcripts: Arc<TranscriptHost>,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    hub: Uuid,
}

impl LaneStopTerminal {
    pub(super) fn new(
        handles: &LaneHandles,
        turns: Arc<dyn TurnComposer>,
        worker_handoff: Arc<dyn WorkerHandoff>,
        status: StatusSink,
    ) -> Self {
        Self {
            turns,
            worker_handoff,
            pool: Arc::clone(&handles.pool),
            status,
            transcripts: Arc::clone(&handles.transcripts),
            user_home: handles.user_home.clone(),
            config: handles.config.clone(),
            hub: handles.hub,
        }
    }
}

impl StopTerminal for LaneStopTerminal {
    /// Reads only Claude transcripts, as Python does (turn_lifecycle.py:629-655). The session row
    /// proves the admission and names the path, which is read only for a row of this hub's machine
    /// and only inside the Claude folder. No error names a path or carries transcript text.
    fn queued_prompt<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<QueuedPromptObservation>>> {
        Box::pin(async move {
            if binding.source != "claude" {
                return Ok(None);
            }
            let row = HookRows::new(&self.pool, &self.status, None, self.hub)
                .get(binding.session)
                .await?
                .filter(|row| {
                    row.machine_id == binding.scope.machine_id
                        && row.project_id == binding.scope.project_id
                        && row.source == binding.source
                        && row.external_id == binding.external_id
                });
            let Some(row) = row else {
                return Ok(None);
            };
            // Before any file call: only a row of this hub's machine is read.
            if self.hub.is_nil() || row.machine_id != self.hub {
                return Err(anyhow!("the session transcript is unavailable"));
            }
            let folders = {
                let config = self.config.borrow();
                TranscriptFolders::new(&self.user_home, Some(&config))
            };
            let permit = Arc::clone(self.transcripts.permits())
                .acquire_owned()
                .await?;
            let prompt = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let path = row.transcript_path.as_deref().map(Path::new);
                TailCursor::at_eof(&folders, &row.source, path)
                    .and_then(|cursor| cursor.latest_queued_prompt())
                    .context("the session transcript could not be read")
            })
            .await??;
            Ok(prompt.map(
                |(provider_turn_key, submitted_at)| QueuedPromptObservation {
                    provider_turn_key,
                    submitted_at,
                },
            ))
        })
    }

    fn record_submit<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.turns.queued_submitted(binding, at)
    }

    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.turns.close_wait(binding, resolution)
    }

    fn staged_handoff<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.worker_handoff.stop(binding).await;
            Ok(())
        })
    }

    fn hold_composer<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        self.turns.hold(binding, BlockReason::ProviderLimit)
    }
}
