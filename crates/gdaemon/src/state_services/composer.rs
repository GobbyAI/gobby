use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::config::exact_key_default;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::composer_ledger::saver::ComposerSaver;
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::host::HostOptions;
use gobby_terminals::repository::{self, State};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::wake_host::settle::{HostStream, host_streams};
use crate::wake_host::{ComposerFeed, NativeComposerLedger};

const INTERVAL: &str = "terminal_host.composer_ledger_save_interval_seconds";
const SERVICE: &str = "composer_ledger";
const LOG_TARGET: &str = "gobby.terminals.composer";

pub(super) struct ComposerOwner {
    pub(super) saver: Arc<ComposerSaver>,
    job: JoinHandle<()>,
    pending_status: Arc<PendingStatus>,
    /// The host events the feed forwards, until the settler takes them.
    pub(super) streams: Option<UnboundedReceiver<HostStream>>,
}

struct PendingStatus(Mutex<Option<FamilyContext>>);

impl PendingStatus {
    fn clear(&self) {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Finish clearing under the lock so Drop cannot leave a delayed clear behind.
        if let Some(ctx) = pending.take() {
            ctx.degraded().clear(SERVICE);
        }
    }
}

impl ComposerOwner {
    pub(super) async fn start(
        ctx: &FamilyContext,
        home: &Path,
        options: &HostOptions,
    ) -> Result<Self> {
        let storage = ctx
            .extension::<NativeComposerLedger>()
            .context("native composer ledger slot is missing")?;
        let values = ctx.config_epoch().active_values;
        let seconds = values
            .get(INTERVAL)
            .or_else(|| exact_key_default(INTERVAL))
            .and_then(serde_json::Value::as_f64)
            .filter(|seconds| (0.1..=30.0).contains(seconds))
            .with_context(|| format!("invalid {INTERVAL}"))?;
        let interval = Duration::from_secs_f64(seconds);
        let ledger = Arc::clone(&storage.0);
        let saver = ComposerSaver::pending(home, Arc::clone(&ledger)).await;
        let pending = match saver.try_acquire().await {
            Ok(()) => {
                ctx.degraded().clear(SERVICE);
                false
            }
            Err(error) => {
                ctx.degraded().mark(SERVICE);
                tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot ownership unavailable; waiting to retry");
                true
            }
        };
        let worker = Arc::clone(&saver);
        let pending_status = Arc::new(PendingStatus(Mutex::new(pending.then(|| ctx.clone()))));
        let worker_status = Arc::clone(&pending_status);
        let options = options.clone();
        let ctx = ctx.clone();
        let (mut forward, streams) = host_streams(SupervisorMode::Owner);
        let job = tokio::spawn(async move {
            if pending {
                loop {
                    tokio::time::sleep(options.health_interval).await;
                    if worker.try_acquire().await.is_ok() {
                        worker_status.clear();
                        tracing::info!(target: LOG_TARGET, "Composer snapshot ownership acquired");
                        break;
                    }
                }
            }
            tokio::join!(
                ComposerFeed::run_owned(&ledger, &options, &mut forward),
                worker.run_periodic(interval),
                settle_local_commands(&ctx, &ledger, interval),
            );
        });
        Ok(Self {
            saver,
            job,
            pending_status,
            streams,
        })
    }

    pub(super) async fn stop(mut self) {
        self.close();
        let _ = (&mut self.job).await;
        self.saver.drained().await;
    }

    fn close(&self) {
        self.saver.close();
        self.job.abort();
        self.pending_status.clear();
    }
}

#[derive(PartialEq, Eq)]
struct CommandTranscript {
    session: Uuid,
    project: Uuid,
    generation: i32,
    external_id: String,
    path: PathBuf,
}

async fn command_transcript(
    pool: &Pool,
    terminal_id: Uuid,
    machine: Uuid,
    epoch: &str,
) -> Result<Option<CommandTranscript>> {
    pool.read_snapshot(async |tx| -> Result<_> {
        let Some(terminal) = repository::get(tx, terminal_id).await? else {
            return Ok(None);
        };
        if terminal.machine_id != machine
            || terminal.state != State::Live
            || terminal.host_epoch.as_deref() != Some(epoch)
        {
            return Ok(None);
        }
        let Some(session_id) = terminal.session_id else {
            return Ok(None);
        };
        let Some(session) = gobby_sessions::store::session_row(tx, session_id).await? else {
            return Ok(None);
        };
        if session.machine_id != machine
            || session.project_id != terminal.project_id
            || session.source != "claude"
        {
            return Ok(None);
        }
        Ok(session.transcript_path.map(|path| CommandTranscript {
            session: session_id,
            project: terminal.project_id,
            generation: terminal.attempt_generation,
            external_id: session.external_id,
            path: path.into(),
        }))
    })
    .await
}

async fn settle_local_commands(
    ctx: &FamilyContext,
    ledger: &tokio::sync::Mutex<gobby_terminals::composer_ledger::ComposerLedger>,
    interval: Duration,
) {
    let (Some(pool), Some(host)) = (ctx.serve_pool(), ctx.extension::<TranscriptHost>()) else {
        return;
    };
    loop {
        tokio::time::sleep(interval).await;
        let (epoch, pending) = {
            let ledger = ledger.lock().await;
            let Some((epoch, _)) = ledger.host_cursor() else {
                continue;
            };
            (epoch.to_owned(), ledger.pending_human_submits())
        };
        if pending.is_empty() {
            continue;
        }
        let host = Arc::clone(&host);
        let config = ctx.config_epoch();
        let Ok(Some(transcripts)) =
            tokio::task::spawn_blocking(move || host.hub_transcripts(Some(&config))).await
        else {
            continue;
        };
        let machine = transcripts.hub;
        let fence = pool.capture_fence();
        for (terminal, sequence, submitted_at) in pending {
            let Ok(id) = Uuid::parse_str(&terminal) else {
                continue;
            };
            let Ok(Some(binding)) = command_transcript(&pool, id, machine, &epoch).await else {
                continue;
            };
            let path = binding.path.clone();
            let folders = transcripts.folders.clone();
            // The cursor's default 64 KiB tail matches the Python transcript cursor.
            let Ok(Some(row_at)) = tokio::task::spawn_blocking(move || {
                TailCursor::at_eof(&folders, "claude", Some(&path))
                    .and_then(|cursor| cursor.latest_local_command_at())
                    .ok()?
                    .map(|time| time.timestamp_millis() as f64 / 1000.0)
            })
            .await
            else {
                continue;
            };
            if row_at >= submitted_at
                && command_transcript(&pool, id, machine, &epoch)
                    .await
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(&binding)
            {
                let mut ledger = ledger.lock().await;
                if fence.is_current() {
                    ledger.settle_local_command(&terminal, &epoch, sequence, submitted_at, row_at);
                }
            }
        }
    }
}

impl Drop for ComposerOwner {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests;
