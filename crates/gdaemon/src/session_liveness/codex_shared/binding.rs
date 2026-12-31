#[cfg(unix)]
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

#[cfg(unix)]
use gobby_core::acp::codex::CodexLaunchOptions;
use gobby_core::acp::codex::{CodexClient, CodexConnectionState, CodexThreadMetadata};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::sessions::{cli_claim::create_time_matches, seat_search::Seat};
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_terminals::native_seat::recorded_cli;
use serde_json::Value;
use uuid::Uuid;

use crate::codex_thread_seat::is_running;
use crate::codex_window_code::HostWindows;
use crate::front_door::hook_execution::lanes::LiveWindows;

use super::{
    BindingEvidence, CodexConnectionGeneration, CodexThreadSeatLookup, CodexThreadSeatRead,
    CodexThreadSeatSnapshot, CodexThreadState, CodexWorkerEvidence, ProviderRead, lookup,
};

#[derive(Clone, Copy)]
pub(crate) struct SeatKey {
    pub(crate) machine: Uuid,
    pub(crate) session: Uuid,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadAuthority {
    Disabled,
    Independent,
    Passive {
        worker: Seat,
        generation: CodexConnectionGeneration,
    },
}

/// Composition supplies this capability when shared Codex is activated.
pub(crate) struct SharedCodexActivation {
    _private: (),
}

/// The observed generation belongs to this one peer-verified passive client.
pub(crate) struct PassiveWorker {
    machine: Uuid,
    worker: Seat,
    generation: CodexConnectionGeneration,
    client: CodexClient,
    revision: Arc<AtomicU64>,
}

impl PassiveWorker {
    #[cfg(unix)]
    pub(crate) async fn connect(
        _activation: &SharedCodexActivation,
        pool: &Pool,
        key: SeatKey,
        worker: Seat,
        endpoint: &Path,
        budget: Duration,
    ) -> anyhow::Result<Option<Self>> {
        let generation = CodexConnectionGeneration(Uuid::new_v4());
        let Some(seat) = current_binding(pool, key, worker, generation).await? else {
            return Ok(None);
        };
        if !current_processes(&seat, worker, &is_running, &LiveWindows).await {
            return Ok(None);
        }
        let options = CodexLaunchOptions {
            daemon_socket: Some(endpoint.to_owned()),
            ..CodexLaunchOptions::default()
        };
        let attached = tokio::time::timeout(
            budget,
            CodexClient::connect_passive(options, worker.pid, worker.create_time),
        )
        .await;
        let Ok(Ok(client)) = attached else {
            return Ok(None);
        };
        let revision = Arc::new(AtomicU64::new(0));
        for method in ["thread/status/changed", "thread/closed"] {
            let revision = Arc::clone(&revision);
            client.register_notification_observer(
                method,
                Arc::new(move |_| {
                    revision.fetch_add(1, Ordering::SeqCst);
                }),
            );
        }
        Ok(Some(Self {
            machine: key.machine,
            worker,
            generation,
            client,
            revision,
        }))
    }

    pub(crate) async fn lookup(
        &self,
        pool: &Pool,
        session: Uuid,
        purpose: CodexThreadSeatRead,
        budget: Duration,
    ) -> anyhow::Result<CodexThreadSeatLookup> {
        let revision = self.revision.load(Ordering::SeqCst);
        let found = read_joined(
            pool,
            SeatKey {
                machine: self.machine,
                session,
            },
            ReadAuthority::Passive {
                worker: self.worker,
                generation: self.generation,
            },
            purpose,
            is_running,
            &LiveWindows,
            async |thread, purpose| {
                tokio::time::timeout(budget, self.read_thread(thread, purpose))
                    .await
                    .ok()
                    .flatten()
            },
        )
        .await?;
        if self.client.state() != CodexConnectionState::Connected
            || revision != self.revision.load(Ordering::SeqCst)
        {
            return Ok(CodexThreadSeatLookup::Unknown);
        }
        Ok(found)
    }

    async fn read_thread(
        &self,
        thread: &str,
        purpose: CodexThreadSeatRead,
    ) -> Option<ProviderRead> {
        let state = match self.client.passive_thread_metadata(thread).await.ok()? {
            CodexThreadMetadata::Idle => CodexThreadState::Idle,
            CodexThreadMetadata::Active {
                waiting_on_approval,
                waiting_on_user_input,
            } => {
                let turn_id = match purpose {
                    CodexThreadSeatRead::Observe => None,
                    CodexThreadSeatRead::Interrupt => {
                        self.client.passive_active_turn_id(thread).await.ok()?
                    }
                };
                CodexThreadState::Active {
                    turn_id,
                    waiting_on_approval,
                    waiting_on_user_input,
                }
            }
            CodexThreadMetadata::NotLoaded => CodexThreadState::NotLoaded,
            CodexThreadMetadata::SystemError => CodexThreadState::SystemError,
        };
        Some(ProviderRead {
            generation: self.generation,
            thread_id: thread.to_owned(),
            ephemeral: Some(false),
            state,
        })
    }
}

pub(crate) async fn read_joined(
    pool: &Pool,
    key: SeatKey,
    authority: ReadAuthority,
    purpose: CodexThreadSeatRead,
    is_running: impl Fn(Seat) -> bool,
    windows: &impl HostWindows,
    read: impl AsyncFn(&str, CodexThreadSeatRead) -> Option<ProviderRead>,
) -> anyhow::Result<CodexThreadSeatLookup> {
    let ReadAuthority::Passive { worker, generation } = authority else {
        return Ok(CodexThreadSeatLookup::Unknown);
    };
    let Some(seat) = current_binding(pool, key, worker, generation).await? else {
        return Ok(CodexThreadSeatLookup::Unknown);
    };
    if !current_processes(&seat, worker, &is_running, windows).await {
        return Ok(CodexThreadSeatLookup::Unknown);
    }
    let Some(observation) = read(&seat.thread_id, purpose).await else {
        return Ok(CodexThreadSeatLookup::Unknown);
    };
    if !current_processes(&seat, worker, &is_running, windows).await
        || current_binding(pool, key, worker, generation)
            .await?
            .as_ref()
            != Some(&seat)
    {
        return Ok(CodexThreadSeatLookup::Unknown);
    }
    Ok(lookup(
        BindingEvidence::Bound(Box::new(seat)),
        Some(observation),
        purpose,
    ))
}

async fn current_processes(
    seat: &CodexThreadSeatSnapshot,
    worker: Seat,
    is_running: &impl Fn(Seat) -> bool,
    windows: &impl HostWindows,
) -> bool {
    if !is_running(worker) || !is_running(seat.tui) {
        return false;
    }
    windows.windows(worker.pid).await.is_some_and(|members| {
        members.iter().any(|window| {
            window.pid == seat.tui.pid
                && create_time_matches(window.create_time, seat.tui.create_time)
        })
    }) && is_running(worker)
        && is_running(seat.tui)
}

async fn current_binding(
    pool: &Pool,
    key: SeatKey,
    worker: Seat,
    generation: CodexConnectionGeneration,
) -> anyhow::Result<Option<CodexThreadSeatSnapshot>> {
    let Ok(worker_pid) = i32::try_from(worker.pid) else {
        return Ok(None);
    };
    if worker_pid == 0 || !worker.create_time.is_finite() || worker.create_time <= 0.0 {
        return Ok(None);
    }
    let machine = key.machine.to_string();
    let Some(row) = pool
        .get()
        .await?
        .query_opt(
            "SELECT s.external_id, s.updated_at AS session_updated_at, s.terminal_context,
                    t.id AS terminal_id, t.host_epoch, t.updated_at AS terminal_updated_at
             FROM sessions s
             JOIN terminals t ON t.session_id = s.id AND t.machine_id = s.machine_id
                    AND t.project_id = s.project_id
                    AND t.id::text = s.terminal_context->>'gobby_terminal_id'
                    AND t.host_epoch = s.terminal_context->>'gobby_host_epoch'
             JOIN codex_thread_hosts h ON h.machine_id = $2 AND h.external_id = s.external_id
                    AND h.host_pid = $3 AND h.host_create_time = $4
             WHERE s.id = $1 AND s.machine_id = $2::text::uuid
               AND s.source = 'codex' AND s.session_type = 'terminal'
               AND s.status = ANY($5::text[]) AND s.external_id <> ''
               AND t.backend = 'native' AND t.state = 'live' AND t.ownership = 'gobby'
               AND t.agent_run_id IS NULL AND t.host_epoch <> ''
               AND NOT EXISTS (
                   SELECT 1 FROM agent_runs r
                   WHERE r.id = s.agent_run_id AND r.status IN ('pending', 'running'))
               AND NOT EXISTS (
                   SELECT 1 FROM session_startup_marks m
                   WHERE m.machine_id = $2 AND m.source = 'codex'
                     AND m.external_id = s.external_id AND m.cli_pid IS NOT NULL)",
            &[
                &key.session,
                &machine,
                &worker_pid,
                &worker.create_time,
                &&TERMINAL_OWNER_STATUSES[..],
            ],
        )
        .await?
    else {
        return Ok(None);
    };
    let context: Value = row.try_get("terminal_context")?;
    let Some((pid, create_time)) = context.as_object().and_then(recorded_cli) else {
        return Ok(None);
    };
    // A CLI can write its own host row before its startup pin is committed.
    if pid == worker.pid {
        return Ok(None);
    }
    Ok(Some(CodexThreadSeatSnapshot {
        machine_id: key.machine,
        session_id: key.session,
        terminal_id: row.try_get("terminal_id")?,
        terminal_epoch: row.try_get("host_epoch")?,
        row_updated_at: row.try_get("session_updated_at")?,
        terminal_updated_at: row.try_get("terminal_updated_at")?,
        tui: Seat { pid, create_time },
        thread_id: row.try_get("external_id")?,
        worker: CodexWorkerEvidence::Live {
            process: worker,
            generation,
        },
        state: CodexThreadState::Unknown,
    }))
}
