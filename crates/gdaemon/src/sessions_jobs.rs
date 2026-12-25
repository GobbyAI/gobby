//! The owned session expiry steps as native steps of the hourly expiry pass. `NATIVE_STEPS`
//! binds five of them, as one cohort, on a hub or standalone lease whose sessions family is
//! Native; otherwise Python stays their owner. `expired-session-variables` is never bound:
//! Python's `expired-session-state` runs that delete with the pending-interaction update.
//! `transcript-processing` of `session-process` binds the same way, alone.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::expiry::{HandoffCandidate, ReleasedTerminals};
use gobby_sessions::jobs::{DueSession, ExpirySettings, ExpiryStep, due_sessions, run_expiry_step};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processing::{PageCursor, run_processing_cycle};
use gobby_sessions::processing_host::{ProcessingParts, ProcessingServices};
use gobby_sessions::status_sink;
use gobby_terminals::session_links::{HandoffTerminal, released_handoff_sessions};
use tokio::sync::watch;
use uuid::Uuid;

use crate::periodic::natives::NativeContext;
use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, SegmentSpec};
use crate::sessions_windows::{ALIASES_KEY, AiModelWindows};

/// Each owned step with its segment, in the order the pass runs them. They share one pool
/// under the lease's write fence, so a replaced lease commits nothing.
pub fn expiry_steps(
    context: &NativeContext<'_>,
    config: &watch::Receiver<ConfigEpoch>,
    sink: &StatusSink,
) -> io::Result<Vec<(SegmentSpec, Arc<dyn NativeStep>)>> {
    let pass = pass(context, config.clone(), Arc::clone(sink))?;
    Ok(ExpiryStep::ALL
        .into_iter()
        .map(|step| {
            let segment = SegmentSpec::Native {
                step: step.name().to_owned(),
                skip_rest_on_error: true,
                error_scope: "expire-pass".to_owned(),
            };
            let native = Expiry {
                pass: Arc::clone(&pass),
                step,
            };
            (segment, Arc::new(native) as Arc<dyn NativeStep>)
        })
        .collect())
}

/// The bound steps' (group, step) keys: all of them bind, or Python keeps every one.
pub const EXPIRY_COHORT: &[(&str, &str)] = &[
    ("session-expire", "idle-inactive-sessions"),
    ("session-expire", "expire-orphaned-handoffs"),
    ("session-expire", "expire-stale-sessions"),
    ("session-expire", "expire-empty-sessions"),
    ("session-expire", "prune-empty-sessions"),
];

pub fn idle_inactive(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    owned(context, ExpiryStep::IdleInactive)
}

pub fn orphaned_handoffs(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    owned(context, ExpiryStep::OrphanedHandoffs)
}

pub fn stale_sessions(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    owned(context, ExpiryStep::StaleSessions)
}

pub fn empty_sessions(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    owned(context, ExpiryStep::EmptySessions)
}

pub fn prune_empty(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    owned(context, ExpiryStep::PruneEmpty)
}

/// One bound step. Its thresholds follow the family's configuration and its status changes go
/// where the family's do, so without the family context it refuses and Python keeps the step.
fn owned(context: &NativeContext<'_>, step: ExpiryStep) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Sessions family context is unavailable"))?;
    let pass = pass(context, family.subscribe_config(), status_sink(family))?;
    Ok(Arc::new(Expiry { pass, step }))
}

/// The pass's pool under the lease's write fence, so a replaced lease commits nothing.
fn pass(
    context: &NativeContext<'_>,
    config: watch::Receiver<ConfigEpoch>,
    sink: StatusSink,
) -> io::Result<Arc<Pass>> {
    Ok(Arc::new(Pass {
        pool: fenced_pool(context)?,
        config,
        home: context.home.to_owned(),
        sink,
    }))
}

/// A pool under the lease's write fence, so a replaced lease commits nothing.
fn fenced_pool(context: &NativeContext<'_>) -> io::Result<Pool> {
    let share = crate::native_pools::lease_pool_share(context.family.and_then(|ctx| ctx.budget()));
    let pool = crate::native_pools::build_set(context.database_url, false, context.fence, share)
        .map_err(io::Error::other)?
        .active;
    if context.fence.is_none() {
        pool.revoke_fence();
    }
    Ok(pool)
}

/// The `transcript-processing` step of `session-process`. Every write goes through the
/// lease-fenced pool, and the step keeps the page cursor between its passes.
pub fn transcript_processing(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Sessions family context is unavailable"))?;
    let pool = Arc::new(fenced_pool(context)?);
    let epoch = family.config_epoch();
    let windows = AiModelWindows::new(Arc::clone(&pool), epoch.active_values.get(ALIASES_KEY));
    let services = ProcessingServices::from_context(
        family,
        ProcessingParts {
            pool,
            windows: Arc::new(windows),
            index_cache: context.home.join("cache").join("transcript-indexes"),
        },
    );
    Ok(Arc::new(Processing(Arc::new((
        services,
        tokio::sync::Mutex::new(None),
    )))))
}

/// The bound step: its collaborators and the cursor its last pass left.
struct Processing(Arc<(ProcessingServices, tokio::sync::Mutex<Option<PageCursor>>)>);

impl NativeStep for Processing {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let (services, cursor) = &*state;
            // The cycle moves the cursor session by session, so a cancelled pass keeps its
            // progress.
            let mut cursor = cursor.lock().await;
            let outcome = run_processing_cycle(services, &mut cursor, services.batch_size()).await;
            NativeOutcome {
                ok: outcome.is_ok(),
                error: outcome
                    .err()
                    .map(|_| "the pending transcript page could not be read".to_owned()),
                next_delay: None,
                count: None,
            }
        })
    }
}

struct Pass {
    pool: Pool,
    config: watch::Receiver<ConfigEpoch>,
    home: PathBuf,
    sink: StatusSink,
}

impl Pass {
    /// The current revision's thresholds. An unset key means Python's default.
    fn settings(&self) -> ExpirySettings {
        let values = Arc::clone(&self.config.borrow().active_values);
        let number = |key: &str, default: f64| {
            values
                .get(key)
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(default)
        };
        ExpirySettings {
            idle_minutes: number("session_lifecycle.active_session_pause_minutes", 30.0),
            stale_hours: number("session_lifecycle.stale_session_timeout_hours", 24.0),
            machine_id: read_machine_id_from_home(&self.home)
                .ok()
                .and_then(|machine| Uuid::parse_str(&machine).ok()),
        }
    }
}

impl Pass {
    async fn run(&self, step: ExpiryStep, stop: &NativeStop) -> Result<(), TransactionError> {
        let settings = self.settings();
        if !step.expires_sessions() {
            return self.commit(step, None, &settings).await;
        }
        let selected = self
            .pool
            .transaction(None, async |tx| due_sessions(tx, step, &settings).await)
            .await?;
        for &id in &selected {
            if *stop.0.borrow() {
                break;
            }
            let due = DueSession {
                id,
                selected: &selected,
            };
            if let Err(error) = self.commit(step, Some(due), &settings).await {
                let Some(sqlstate) = error.refusal() else {
                    return Err(error);
                };
                // The step stays ok: a failed one would skip the later steps' sessions.
                tracing::warn!(
                    step = step.name(), session_id = %id, sqlstate,
                    "a session could not be expired"
                );
            }
        }
        Ok(())
    }

    async fn commit(
        &self,
        step: ExpiryStep,
        due: Option<DueSession<'_>>,
        settings: &ExpirySettings,
    ) -> Result<(), TransactionError> {
        self.pool
            .transaction(None, async |tx| {
                run_expiry_step(tx, step, due, settings, &TerminalsTable, &self.sink).await
            })
            .await
            .map(|_| ())
    }
}

struct Expiry {
    pass: Arc<Pass>,
    step: ExpiryStep,
}

impl NativeStep for Expiry {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let (pass, step) = (Arc::clone(&self.pass), self.step);
        Box::pin(async move {
            let outcome = pass.run(step, &stop).await;
            NativeOutcome {
                ok: outcome.is_ok(),
                error: outcome.err().map(|error| error.to_string()),
                next_delay: None,
                count: None,
            }
        })
    }
}

/// The terminal family's own read.
struct TerminalsTable;

impl ReleasedTerminals for TerminalsTable {
    fn released_handoff_sessions<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        candidates: &'a [HandoffCandidate],
    ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>> {
        Box::pin(async move {
            let candidates: Vec<_> = candidates
                .iter()
                .map(|candidate| HandoffTerminal {
                    session_id: candidate.session_id,
                    terminal_id: candidate.terminal_id.clone(),
                    project_id: candidate.project_id,
                    machine_id: candidate.machine_id,
                })
                .collect();
            released_handoff_sessions(tx, &candidates).await
        })
    }
}
