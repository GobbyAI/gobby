//! The session processor's production host: its ledger, clocks, transcript roots, session
//! reads, event owners and the transcript mirror over the worker's ops.
//!
//! Unbound arms, each answering Ok with no effect:
//! - quota: `reads_quota` is false, so `observe_quota` never runs. Python's
//!   `collect_live_quota` (processor_quota.py:65) reaches the daemon's one per-machine
//!   `UsageService`, which the lane handles do not carry, and a second instance would split its
//!   provider write locks and drop its alert sink.
//! - `Speech`: the attached-session speech feed (processor_stats.py:36), held for L9.
//! - `Usage`: the `token_event` and `session_usage_updated` broadcasts (broadcast.py:351/360),
//!   held for L9.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::end_turn::end_turn;
use gobby_agents::turn::{Cursor, TurnDisposition, TurnEvidence, current_turn};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::json::Json;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::AttachedVoice;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::{
    LiveLedger, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal,
};
use gobby_sessions::status_sink_from;
use gobby_sessions::transcript_mirror::TranscriptMirror;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_voice::attached::AttachedSpeech;
use serde_json::json;
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::super::LaneHandles;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::sessions_windows::{ALIASES_KEY, AiModelWindows};
use crate::transcript_mirror_ops::{PLACE_WAIT_KEY, WorkerTranscriptMirror};

pub(super) struct EndProcessorHost<C> {
    pool: Arc<Pool>,
    windows: AiModelWindows,
    hub: Uuid,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    publisher: Arc<dyn FramePublisher>,
    sink: StatusSink,
    mirror: WorkerTranscriptMirror<C>,
    speech: Option<Arc<AttachedSpeech>>,
    started: Instant,
}

impl<C> EndProcessorHost<C> {
    /// Reads and starts nothing: the model aliases come from the epoch published now.
    pub(super) fn new(handles: &LaneHandles, ops: WorkerOps<C>) -> Self {
        let windows = AiModelWindows::new(
            Arc::clone(&handles.pool),
            handles.config.borrow().active_values.get(ALIASES_KEY),
        );
        Self {
            pool: Arc::clone(&handles.pool),
            windows,
            hub: handles.hub,
            user_home: handles.user_home.clone(),
            config: handles.config.clone(),
            publisher: Arc::clone(&handles.publisher),
            sink: status_sink_from(
                Arc::clone(&handles.publisher),
                Some(Arc::clone(&handles.status)),
                Some(Arc::clone(&handles.activity)),
            ),
            mirror: WorkerTranscriptMirror::new(Arc::clone(&handles.pool), ops)
                .with_place_wait(handles.config.borrow().active_values.get(PLACE_WAIT_KEY)),
            speech: handles.attached_speech.clone(),
            started: Instant::now(),
        }
    }

    fn rows(&self) -> HookRows<'_> {
        HookRows::new(&self.pool, &self.sink, None, self.hub)
    }

    /// Python's `_notify_session_change`: a `session_event` for the row's project.
    async fn notify(&self, session_id: Uuid, event: &'static str) -> Result<(), DomainError> {
        if let Some(row) = self.rows().get(session_id).await? {
            (self.sink)(StatusEffects {
                session_id,
                project_id: row.project_id,
                event,
                transition: None,
            });
        }
        Ok(())
    }

    /// `session_manager.touch`: refreshes `updated_at` and nothing else.
    async fn touch(&self, session_id: Uuid) -> Result<(), DomainError> {
        self.pool
            .transaction(None, async |txn| {
                txn.execute(
                    "UPDATE sessions SET updated_at = now() WHERE id = $1",
                    &[&session_id],
                )
                .await?;
                Ok::<_, TransactionError>(())
            })
            .await
            .map_err(DomainError::internal)
    }

    /// Python's `reduce_transcript_interrupt`: ends the current turn as user-interrupted.
    async fn end_interrupted_turn(
        &self,
        session_id: Uuid,
        source: String,
        cursor: u64,
    ) -> Result<(), DomainError> {
        let current = current_turn(&self.pool, session_id)
            .await
            .map_err(|_| turn_storage())?;
        let evidence = TurnEvidence {
            source,
            generation: Some(current.as_ref().map_or(0, |turn| turn.generation)),
            provider_turn_key: current.and_then(|turn| turn.provider_turn_key),
            request_id: None,
            cursor: Cursor::try_from(&Json::Int(cursor.to_string())).ok(),
            event_time: Utc::now(),
        };
        let disposition = TurnDisposition::UserInterrupted;
        end_turn(
            &self.pool,
            session_id,
            disposition,
            evidence,
            None,
            self.sink.clone(),
        )
        .await?;
        Ok(())
    }
}

fn turn_storage() -> DomainError {
    DomainError::new(DomainErrorClass::Internal, "the turn lifecycle read failed")
}

impl<C: WorkerChannel + Send + Sync + 'static> ProcessorHost for EndProcessorHost<C> {
    fn ledger(&self) -> Option<LiveLedger<'_>> {
        Some(LiveLedger {
            pool: &self.pool,
            windows: &self.windows,
        })
    }

    fn wall_clock(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn reads_quota(&self, _: &str, _: &QuotaSignal) -> bool {
        false
    }

    fn turn_generation(&self, id: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            let current = current_turn(&self.pool, id)
                .await
                .map_err(|_| turn_storage())?;
            Ok(current.map_or(0, |turn| turn.generation))
        })
    }

    fn observe_quota<'a>(
        &'a self,
        _: &'a str,
        _: String,
        _: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }

    fn local_machine(&self) -> Uuid {
        self.hub
    }

    fn transcript_roots(&self) -> Vec<PathBuf> {
        TranscriptFolders::new(&self.user_home, Some(&*self.config.borrow())).roots()
    }

    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
        Box::pin(async move {
            Ok(self.rows().get(id).await?.map(|row| ProcessorSession {
                machine_id: row.machine_id,
                source: row.source,
                transcript_path: row.transcript_path.map(PathBuf::from),
            }))
        })
    }

    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
        Box::pin(async move {
            match event {
                ProcessorEvent::Revive(id) => {
                    self.rows()
                        .revive_expired_terminal_session(id, None)
                        .await?;
                }
                ProcessorEvent::Touch(id) => self.touch(id).await?,
                ProcessorEvent::EndInterruptedTurn {
                    session_id,
                    source,
                    cursor,
                } => {
                    self.end_interrupted_turn(session_id, source, cursor)
                        .await?
                }
                ProcessorEvent::SessionUpdated(id) => self.notify(id, "session_updated").await?,
                ProcessorEvent::ActivityLineChanged(id) => {
                    self.notify(id, "session_activity_line_changed").await?;
                }
                ProcessorEvent::SessionMessage {
                    session_id,
                    message,
                    complete,
                } => {
                    let frame = json!({
                        "type": "session_message",
                        "session_id": session_id,
                        "message": message,
                        "complete": complete,
                    });
                    // A subscriber that misses it reloads the transcript.
                    let _ = self
                        .publisher
                        .publish_frames(&frame, vec![frame.to_string()]);
                }
                ProcessorEvent::Speech {
                    session_id,
                    message,
                    complete,
                } => {
                    if let (Some(speech), Some(message)) = (&self.speech, message.as_object()) {
                        // Best effort: speech never holds up the transcript.
                        let _ = speech
                            .feed_attached_session(&session_id.to_string(), message, complete)
                            .await;
                    }
                }
                ProcessorEvent::Usage(_) => {}
            }
            Ok(())
        })
    }

    fn transcript_mirror(&self) -> Option<&dyn TranscriptMirror> {
        Some(&self.mirror)
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}
