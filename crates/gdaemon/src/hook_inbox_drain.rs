//! The hub's startup inbox drain: one pass over its own local hook inbox
//! (Python `src/gobby/hooks/inbox.py:496-730`), returned to the recovery barrier as
//! [`DrainFields`], and the startup barrier over such passes (`barrier`).
//!
//! Dormant: nothing registers it for `RecoverySlot::HookInboxDrain` until the flip.
//! The machine is the hub's own: the drain reads its Gobby home's `machine_id` at each pass,
//! refuses the pass when that read fails, and never takes the machine from a caller or an
//! envelope. An envelope is admitted only when it names that machine exactly.
//! Hook envelopes run through an injected [`ReplayDispatch`] and delivery receipts through
//! the injected [`ReceiptAck`]; this module makes no HTTP call.
//!
//! A per-file error Python lets propagate, from the ledger or an inbox file step, ends the
//! pass with an error that names only the file and the error's kind (record.md T-4). Other
//! per-file errors warn and retain the file. Named difference: a hook file the drain cannot
//! read is retained, where Python quarantines it; the drain moves a file only through an
//! open handle.

mod acks;
mod barrier;
mod classification;
pub(crate) use classification::{HookRecoveryPool, HookRecoveryPoolBinding};
pub(crate) mod periodic;
mod registration;
mod replay_binding;
pub mod session_end;
mod unrun;

pub use acks::AckWait;
pub(crate) use periodic::record_dispatch_settled;
pub(crate) use replay_binding::replay_target;

use crate::{
    hook_receipt_ack::{ReceiptAck, ReceiptAckOutcome},
    hook_spool::{
        self, DrainClaim, SpoolIdentity, hook_paths, prepare_drain, read_bytes, spool_gone,
    },
};
use anyhow::{Context, Result};
use gobby_core::{
    config::hook_inbox::BarrierTiming,
    durable_file::FileLock,
    family::{FamilyContext, lifecycle::HookError},
    hook_ledger::{EpochScope, Ledger, envelope_timestamp_ms_from_inbox_path},
    machine::read_machine_id_from_home,
    postgres_pool::Pool,
    recovery_step::{DrainFields, NativeRecoveryStep, StepInput, StepOutput},
    route_family::BoxFut,
};
use gobby_ingress::replay_decision::{ReplayRequest, decide_admitted_replay};
use gobby_sessions::hook_rows::HookMutationScope;
use serde_json::{Map, Value};
#[cfg(test)]
use std::time::Duration;
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use uuid::Uuid;

/// Python `drain_restart_hook_inbox(timeout_seconds=5.0)`: the startup barrier's budget.
#[cfg(test)]
pub const BARRIER_BUDGET: Duration = Duration::from_secs(5);
/// The barrier's absolute bound from its start, which no renewal passes. Python has none; a
/// hard timeout only fences the residue, and the periodic pass reruns the barrier.
#[cfg(test)]
pub const BARRIER_HARD_LIMIT: Duration = Duration::from_secs(60);
/// Marks a per-file error that Python lets propagate, from the ledger or an inbox file
/// step: it ends the pass, so the barrier fails (record.md T-4). Any other per-file error
/// warns and retains the file. Read by downcast only.
#[derive(Debug)]
struct PassFault;

impl std::fmt::Display for PassFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("pass-ending drain error")
    }
}

trait Fatal<T> {
    /// Marks this step's error as a [`PassFault`].
    fn fatal(self) -> Result<T>;
}

impl<T, E: Into<anyhow::Error>> Fatal<T> for std::result::Result<T, E> {
    fn fatal(self) -> Result<T> {
        self.map_err(|error| error.into().context(PassFault))
    }
}

/// What a log line or a degraded cause says of a per-file error: the file's name and the
/// error's kind, never a path, file content or envelope field.
fn fault_text(path: &Path, error: &anyhow::Error) -> String {
    let name = path.file_name().map_or_else(
        || "<unnamed>".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let kind = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .map_or_else(
            || "non-io error".to_owned(),
            |error| format!("{:?}", error.kind()),
        );
    format!("{name}: {kind}")
}

const SESSION_HEADER: &str = "X-Gobby-Session-Id";
/// The provider's own session keys in a hook body, in Python `PROVIDER_SESSION_KEYS` order.
pub(crate) const PROVIDER_SESSION_KEYS: [&str; 4] = [
    "session_id",
    "sessionId",
    "conversationId",
    "conversation_id",
];
/// The session type the replay fence's provider-id lookup reads.
const TERMINAL_SESSION_TYPE: &str = "terminal";
/// Python's receipt claim suffix: `<ack>.json.<owner>.claimed.tmp`.
const PYTHON_CLAIM_SUFFIX: &str = ".claimed.tmp";

/// The answer of one admitted hook dispatch, in the terms of Python's replay statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// 2xx: the hook ran.
    Settled,
    /// 409: another owner holds the envelope's processing claim.
    Duplicate,
    /// 401.
    AuthRejected,
    /// A conclusively stale or permanently invalid end was refused before any end effect.
    Archived(&'static str),
    /// 403 `hook_machine_mismatch`.
    MachineMismatch,
    /// The session's admission timed out; its later envelopes wait for the next pass.
    AdapterTimeout,
    /// Any other failure. The envelope stays.
    Failed,
    /// The dispatcher's mutation fence found the session outside its [`ReplayBinding`]
    /// before any effect. The envelope stays, unmarked.
    BindingChanged,
}

/// The session ownership the drain checked on the hub just before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayBinding {
    pub hub_machine: Uuid,
    /// The envelope's session as its row stood at the check; `None` when no row named it.
    pub session: Option<CheckedSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedSession {
    pub id: Uuid,
    pub project_id: Uuid,
}

impl ReplayBinding {
    /// The checked session and the scope every hook mutation for it must still match.
    pub fn mutation_scope(&self) -> Option<(Uuid, HookMutationScope)> {
        self.session.map(|session| {
            (
                session.id,
                HookMutationScope {
                    machine_id: self.hub_machine,
                    project_id: session.project_id,
                },
            )
        })
    }
}

/// Runs one admitted hook envelope. The flip binds the admitted dispatcher.
///
/// Contract: the dispatcher holds every effect for a bound session to
/// [`ReplayBinding::mutation_scope`] through the hook mutation fence, which locks the session
/// row and compares its machine and project. A row that no longer matches answers
/// [`DispatchOutcome::BindingChanged`] before any effect. [`DispatchOutcome::Settled`] means
/// the dispatcher finalized the envelope's marker, so a pass that fails after it never
/// dispatches the hook again.
pub trait ReplayDispatch: Send + Sync {
    fn recover_end(&self, _end: session_end::PendingEnd) -> BoxFut<'_, DispatchOutcome> {
        Box::pin(async { DispatchOutcome::Failed })
    }
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome>;

    /// Closes the call that a superseded after-tool hook proves ended, under the same mutation
    /// scope, without running the hook. `Ok` also covers a hook that closes nothing; an error
    /// keeps the envelope queued.
    fn close_archived<'a>(
        &'a self,
        _envelope: &'a Value,
        _binding: ReplayBinding,
    ) -> BoxFut<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// The native step for `RecoverySlot::HookInboxDrain`. Its passes run in tasks it owns, so
/// one can outlive a barrier that stopped waiting for it; `stop` ends them.
pub struct HubInboxDrain {
    core: Arc<Core>,
}

struct Core {
    timing: BarrierTiming,
    pool: Arc<Pool>,
    /// The Gobby home whose `machine_id` names the hub, read at each pass.
    gobby_home: PathBuf,
    inbox: PathBuf,
    ledger: Ledger,
    dispatch: Arc<dyn ReplayDispatch>,
    receipts: Arc<dyn ReceiptAck>,
    /// One pass at a time per drain; a second waits, as Python's pass lock does. A pass owns
    /// it until the pass ends.
    pass: Arc<tokio::sync::Mutex<()>>,
    passes: Mutex<barrier::Passes>,
    periodic: Mutex<periodic::PeriodicState>,
    /// The budgets of the barriers now waiting, renewed by each hook a pass settles.
    budgets: Mutex<Vec<Arc<barrier::Budget>>>,
    /// Set only when the recovery driver runs this step; `settle_acks` settles nothing before.
    armed: AtomicBool,
}

/// The hub's machine for one pass: the home's `machine_id` text as written, and its UUID.
struct Hub {
    text: String,
    id: Uuid,
}

impl Hub {
    /// Reads the hub's machine from `gobby_home`. A missing, empty, unreadable or non-UUID
    /// machine id refuses the pass.
    async fn read(gobby_home: &Path) -> Result<Self, HookError> {
        let home = gobby_home.to_owned();
        let text = tokio::task::spawn_blocking(move || read_machine_id_from_home(&home))
            .await
            .map_err(ordinary)?
            .map_err(|error| ordinary(format!("hub machine unavailable: {}", error.code())))?;
        let id = Uuid::try_parse(&text)
            .map_err(|_| ordinary("hub machine unavailable: machine_id is not a UUID"))?;
        Ok(Self { text, id })
    }

    /// Admits an envelope naming this machine exactly, with no verified node identity.
    fn admits(&self, envelope_machine: Option<&str>) -> bool {
        matches!(
            EpochScope::admit(envelope_machine, None, Ok(self.text.as_str())),
            Ok(EpochScope::Local)
        )
    }
}

/// What a supported envelope is, as Python's `load_envelope` validates it.
enum Shape<'a> {
    Receipt {
        receipt_id: &'a str,
        generation: i64,
    },
    Hook,
}

impl HubInboxDrain {
    #[cfg(test)]
    pub(crate) fn dispatch_port(&self) -> Arc<dyn ReplayDispatch> {
        Arc::clone(&self.core.dispatch)
    }

    pub fn new(
        pool: Arc<Pool>,
        gobby_home: PathBuf,
        inbox: PathBuf,
        dispatch: Arc<dyn ReplayDispatch>,
        receipts: Arc<dyn ReceiptAck>,
    ) -> Self {
        let timing =
            BarrierTiming::resolve(|_| None).expect("valid hook barrier registry defaults");
        Self::with_timing(pool, gobby_home, inbox, dispatch, receipts, timing)
    }

    pub(crate) fn with_timing(
        pool: Arc<Pool>,
        gobby_home: PathBuf,
        inbox: PathBuf,
        dispatch: Arc<dyn ReplayDispatch>,
        receipts: Arc<dyn ReceiptAck>,
        timing: BarrierTiming,
    ) -> Self {
        Self {
            core: Arc::new(Core {
                timing,
                pool,
                gobby_home,
                ledger: Ledger::new(inbox.clone()),
                inbox,
                dispatch,
                receipts,
                pass: Arc::default(),
                passes: Mutex::default(),
                periodic: Mutex::default(),
                budgets: Mutex::default(),
                armed: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) async fn stop_for_shutdown(&self) -> Result<(), HookError> {
        self.stop(self.core.timing.hard_limit).await
    }
}

#[derive(Clone, Copy)]
enum DrainWindow<'a> {
    Recovery(i64),
    Periodic(&'a periodic::PeriodicAttempt),
}

impl DrainWindow<'_> {
    fn keeps(self, path: &Path) -> bool {
        match self {
            Self::Recovery(horizon) => is_live(path, horizon),
            Self::Periodic(attempt) => attempt.is_fresh(path),
        }
    }
}

impl Core {
    fn check_periodic(&self, attempt: Option<&periodic::PeriodicAttempt>) -> Result<()> {
        if let Some(attempt) = attempt {
            if self.stopping() {
                return Err(anyhow::anyhow!("the drain is stopping")).fatal();
            }
            attempt
                .check_live(&self.pool)
                .map_err(|error| anyhow::anyhow!("{error:?}"))
                .fatal()?;
        }
        Ok(())
    }

    /// One pass, run by the task that holds the pass lock. Each hook it settles or refuses
    /// for good adds to `own` and renews every waiting barrier's budget at that instant. A
    /// stopping drain starts no pass, and a pass stops before its next file.
    async fn pass(
        self: &Arc<Self>,
        window: DrainWindow<'_>,
        own: &AtomicU64,
    ) -> Result<(), HookError> {
        hook_spool::require_drain_provider().map_err(ordinary)?;
        if self.stopping() {
            return Err(ordinary("the drain is stopping"));
        }
        // The hub is the home's machine, read before the pass touches the inbox.
        let hub = Hub::read(&self.gobby_home).await?;
        let attempt = match window {
            DrainWindow::Recovery(_) => None,
            DrainWindow::Periodic(attempt) => {
                attempt.preflight(&self.pool).await?;
                Some(attempt)
            }
        };
        let inbox = self.inbox.clone();
        let check = attempt.cloned();
        let core = Arc::clone(self);
        let lock = tokio::task::spawn_blocking(move || {
            core.check_periodic(check.as_ref()).map_err(ordinary)?;
            let lock = prepare_drain(&inbox).map_err(ordinary)?;
            if lock.is_some() {
                core.check_periodic(check.as_ref()).map_err(ordinary)?;
                restore_python_claims(&inbox).map_err(ordinary)?;
            }
            Ok::<_, HookError>(lock)
        })
        .await
        .map_err(ordinary)??;
        let Some(lock) = lock else {
            return Ok(());
        };
        let lock = Arc::new(lock);
        let mut timed_out = HashSet::new();
        for path in self.listing().await? {
            if self.stopping() {
                return if attempt.is_some() {
                    Err(ordinary("the drain is stopping"))
                } else {
                    Ok(())
                };
            }
            if let Some(attempt) = attempt {
                attempt.check_live(&self.pool)?;
            }
            match self
                .drain_file(&hub, &path, window, &lock, &mut timed_out)
                .await
            {
                Ok(0) => (),
                Ok(settled) => {
                    own.fetch_add(settled, Ordering::Relaxed);
                    self.settled(tokio::time::Instant::now());
                }
                Err(error) if error.downcast_ref::<PassFault>().is_some() => {
                    let text = fault_text(&path, &error);
                    tracing::warn!(target: "gobby.hooks", "hub hook drain pass failed at {text}");
                    return Err(ordinary(format!("pass failed at {text}")));
                }
                Err(error) => tracing::warn!(
                    target: "gobby.hooks",
                    "hub hook drain retaining {}",
                    fault_text(&path, &error)
                ),
            }
        }
        self.recover_orphaned_ends(attempt, hub.id).await?;
        if let Some(attempt) = attempt {
            if self.stopping() {
                return Err(ordinary("the drain is stopping"));
            }
            attempt.check_live(&self.pool)?;
            periodic::record_completed_periodic_pass();
        }
        Ok(())
    }

    async fn listing(&self) -> Result<Vec<PathBuf>, HookError> {
        let inbox = self.inbox.clone();
        tokio::task::spawn_blocking(move || hook_paths(&inbox))
            .await
            .map_err(ordinary)?
            .map_err(ordinary)
    }

    /// Python `_classify_inbox_files`, read-only: what remains after the pass. A timed-out
    /// answer also names the sessions and runs of its valid residue hooks (Python
    /// `_unresolved_envelope_identities`).
    async fn classify(
        &self,
        replayed: u64,
        horizon_ms: i64,
        timed_out: bool,
    ) -> Result<DrainFields, HookError> {
        let paths = self.listing().await?;
        let (residue, live, receipts, runs, sessions) = tokio::task::spawn_blocking(move || {
            let (mut residue, mut live, mut receipts) = (0, 0, 0);
            let (mut runs, mut sessions) = (BTreeSet::new(), BTreeSet::new());
            for path in paths {
                let envelope = read_bytes(&path)
                    .ok()
                    .and_then(|(bytes, _, _)| serde_json::from_slice::<Value>(&bytes).ok());
                if envelope
                    .as_ref()
                    .is_some_and(|envelope| matches!(shape(envelope), Some(Shape::Receipt { .. })))
                {
                    receipts += 1;
                } else if is_live(&path, horizon_ms) {
                    live += 1;
                } else {
                    residue += 1;
                    if timed_out
                        && let Some(envelope) = &envelope
                        && let Some(Shape::Hook) = shape(envelope)
                        && let Some(map) = envelope.as_object()
                    {
                        barrier::identities(map, &mut runs, &mut sessions);
                    }
                }
            }
            (residue, live, receipts, runs, sessions)
        })
        .await
        .map_err(ordinary)?;
        Ok(DrainFields {
            replayed,
            timed_out,
            unresolved_run_ids: runs.into_iter().collect(),
            unresolved_session_ids: sessions.into_iter().collect(),
            residue_hook_count: residue,
            live_hook_count: live,
            receipt_count: receipts,
        })
    }

    /// One file; answers how many hooks it settled or refused for good. Any error retains
    /// the file for the next pass; a [`PassFault`] error also ends the current pass.
    async fn drain_file(
        &self,
        hub: &Hub,
        path: &Path,
        window: DrainWindow<'_>,
        lock: &Arc<FileLock>,
        timed_out: &mut HashSet<String>,
    ) -> Result<u64> {
        let owned = path.to_owned();
        let (bytes, age, mut identity) =
            tokio::task::spawn_blocking(move || read_bytes(&owned)).await??;
        identity._drain_lock = Some(lock.clone());
        let attempt = match window {
            DrainWindow::Recovery(_) => None,
            DrainWindow::Periodic(attempt) => Some(attempt),
        };
        self.check_periodic(attempt)?;
        let Ok(envelope) = serde_json::from_slice::<Value>(&bytes) else {
            quarantine(path, "invalid_json", &identity).await?;
            return Ok(0);
        };
        let Some(shape) = shape(&envelope) else {
            quarantine(path, "invalid_envelope", &identity).await?;
            return Ok(0);
        };
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("invalid envelope filename")?;
        if let Shape::Receipt {
            receipt_id,
            generation,
        } = shape
        {
            self.settle_receipt_in_pass(
                hub,
                path,
                id,
                (receipt_id, generation),
                &identity,
                attempt,
            )
            .await?;
            return Ok(0);
        }
        if window.keeps(path) {
            return Ok(0);
        }
        let map = envelope.as_object().context("envelope is an object")?;
        let session = session_key(map);
        if session.is_some_and(|session| timed_out.contains(session)) {
            return Ok(0);
        }
        let live = self.ledger.is_active(id, None).await.fatal()?;
        let processed = self.ledger.is_processed(id).await.fatal()?;
        if self.ledger.is_refused(id).await.fatal()? {
            // The live door refused this hook's claim as another CLI's. It never runs; its
            // record is released only once the file has moved.
            let expected = self.ledger.marker(id).await.fatal()?;
            self.check_periodic(attempt)?;
            if !quarantine(path, "session_claimant_mismatch", &identity).await? {
                return Ok(0);
            }
            self.check_periodic(attempt)?;
            self.ledger
                .remove_spool_marker(id, expected, false, spool_gone(path))
                .await
                .fatal()?;
            return Ok(1);
        }
        let binding = match self.binding_on_hub(hub, map).await {
            Ok(binding) => binding,
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", "cannot recheck hook session: {error:#}");
                return Ok(0);
            }
        };
        let marked = match binding {
            Ok(binding)
                if unrun::event_type(map) == "session_end"
                    && text(map.get("response_capability")) == Some("hook-response.v1") =>
            {
                self.marked_end(id, binding, live, attempt).await?
            }
            _ => None,
        };
        let outcome = match (binding, marked) {
            (_, Some(outcome)) => outcome,
            (Ok(binding), None) => {
                let request = ReplayRequest {
                    envelope_id: id,
                    envelope: map,
                    age_seconds: age,
                    processed,
                    live,
                };
                let decision =
                    decide_admitted_replay(&self.pool, hub.id, request, binding.mutation_scope())
                        .await;
                let disposition = decision.disposition;
                if disposition != "execute" {
                    // The call closes before the file moves, so a crash between them retries.
                    if disposition == "archived" && unrun::event_type(map) == "after_tool" {
                        self.check_periodic(attempt)?;
                        let closed = self.dispatch.close_archived(&envelope, binding).await;
                        if closed.is_err() {
                            unrun::log_unclosed(map, age);
                            return Ok(0);
                        }
                    }
                    let settled = self
                        .apply(id, path, disposition, &identity, attempt)
                        .await?;
                    // An unlink settles nothing, so its file tells whether it went.
                    if settled > 0
                        || disposition == "unlink" && matches!(spool_gone(path)(), Ok(true))
                    {
                        unrun::log_unrun(&decision, map, age, binding.session);
                    }
                    return Ok(settled);
                }
                if hub.admits(text(
                    map.get("input_data")
                        .and_then(|data| data.get("machine_id")),
                )) {
                    self.check_periodic(attempt)?;
                    self.ledger.clear_stale(id, None).await.fatal()?;
                    self.check_periodic(attempt)?;
                    self.dispatch.dispatch(id, &envelope, binding).await
                } else {
                    DispatchOutcome::MachineMismatch
                }
            }
            (Err(DispatchOutcome::AuthRejected | DispatchOutcome::MachineMismatch), None)
                if processed =>
            {
                return self.apply(id, path, "unlink", &identity, attempt).await;
            }
            (Err(outcome), None) => outcome,
        };
        self.check_periodic(attempt)?;
        match outcome {
            DispatchOutcome::Settled => {
                // The dispatcher finalized the hook's marker, so a later pass finds it
                // processed. A producer's replacement is kept by identity. A failed mark or
                // unlink keeps the file and ends the pass, as Python's raise does
                // (`inbox.py:659`, `:673`).
                self.ledger
                    .mark_processed(id, None, text(map.get("hook_type")))
                    .await
                    .fatal()?;
                let disposition = decide_admitted_replay(
                    &self.pool,
                    hub.id,
                    ReplayRequest {
                        envelope_id: id,
                        envelope: map,
                        age_seconds: age,
                        processed: true,
                        live: false,
                    },
                    binding.ok().and_then(|binding| binding.mutation_scope()),
                )
                .await
                .disposition;
                match self.apply(id, path, disposition, &identity, attempt).await {
                    Err(error) if error.downcast_ref::<PassFault>().is_some() => Err(error),
                    Err(error) => {
                        tracing::warn!(
                            target: "gobby.hooks",
                            "hub hook drain retaining settled {}",
                            fault_text(path, &error)
                        );
                        Ok(1)
                    }
                    Ok(_) => Ok(1),
                }
            }
            DispatchOutcome::Duplicate
            | DispatchOutcome::Failed
            | DispatchOutcome::BindingChanged => Ok(0),
            DispatchOutcome::AdapterTimeout => {
                if let Some(session) = session {
                    timed_out.insert(session.to_owned());
                }
                Ok(0)
            }
            disposition @ (DispatchOutcome::AuthRejected | DispatchOutcome::Archived(_)) => {
                // Python order: quarantine, then release the processing claim by id once the
                // file has moved; a file the dispatcher replaced keeps both.
                let expected = self.ledger.marker(id).await.fatal()?;
                self.check_periodic(attempt)?;
                let reason = match disposition {
                    DispatchOutcome::Archived(reason) => reason,
                    _ => "replay_auth_rejected",
                };
                if !quarantine(path, reason, &identity).await? {
                    return Ok(0);
                }
                self.check_periodic(attempt)?;
                self.ledger
                    .remove_spool_marker(id, expected, true, || Ok(true))
                    .await
                    .fatal()?;
                Ok(1)
            }
            DispatchOutcome::MachineMismatch => {
                Ok(quarantine(path, "hook_machine_mismatch", &identity)
                    .await?
                    .into())
            }
        }
    }

    /// Applies a non-execute decision; answers whether it counts as replay progress.
    async fn apply(
        &self,
        id: &str,
        path: &Path,
        disposition: &str,
        identity: &SpoolIdentity,
        attempt: Option<&periodic::PeriodicAttempt>,
    ) -> Result<u64> {
        self.check_periodic(attempt)?;
        match disposition {
            "unlink" => {
                unlink(path, identity).await.fatal()?;
                Ok(0)
            }
            "requeued" => {
                let expected = self.ledger.marker(id).await.fatal()?;
                self.check_periodic(attempt)?;
                if unlink(path, identity).await.fatal()? {
                    self.check_periodic(attempt)?;
                    self.ledger
                        .remove_spool_marker(id, expected, false, spool_gone(path))
                        .await
                        .fatal()?;
                }
                Ok(0)
            }
            "archived" => Ok(quarantine(path, "superseded_hook", identity).await?.into()),
            "below_floor" => {
                self.release_claim(id, path, identity).await?;
                self.check_periodic(attempt)?;
                quarantine(path, "below_floor_response_capability", identity).await?;
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    async fn release_claim(&self, id: &str, path: &Path, identity: &SpoolIdentity) -> Result<()> {
        let expected = self.ledger.marker(id).await.fatal()?;
        let (path, identity) = (path.to_owned(), identity.clone());
        self.ledger
            .remove_spool_marker(id, expected, true, move || identity.matches(&path))
            .await
            .fatal()?;
        Ok(())
    }
}

impl Core {
    /// Ruling 682211bb. A receipt id that is not a UUID, or a generation past `i32`, is
    /// not definitively settled: the file stays, with no acknowledgment. Answers whether the
    /// receipt was consumed.
    async fn settle_receipt(
        &self,
        hub: &Hub,
        path: &Path,
        id: &str,
        receipt_id: &str,
        generation: i64,
        identity: &SpoolIdentity,
    ) -> Result<bool> {
        self.settle_receipt_in_pass(hub, path, id, (receipt_id, generation), identity, None)
            .await
    }

    async fn settle_receipt_in_pass(
        &self,
        hub: &Hub,
        path: &Path,
        id: &str,
        (receipt_id, generation): (&str, i64),
        identity: &SpoolIdentity,
        attempt: Option<&periodic::PeriodicAttempt>,
    ) -> Result<bool> {
        let (Ok(receipt_id), Ok(generation)) =
            (Uuid::try_parse(receipt_id), i32::try_from(generation))
        else {
            return Ok(false);
        };
        let (owned, claimed) = (path.to_owned(), identity.clone());
        let Some(claim) = tokio::task::spawn_blocking(move || DrainClaim::take(&owned, &claimed))
            .await?
            .fatal()?
        else {
            return Ok(false);
        };
        let mut refused = false;
        let marked = async {
            self.check_periodic(attempt)?;
            let carriers = match self.receipts.acknowledge(hub.id, receipt_id, generation, id).await {
                ReceiptAckOutcome::Committed { carrying_envelope_ids } => carrying_envelope_ids,
                ReceiptAckOutcome::Stale | ReceiptAckOutcome::Absent => {
                    tracing::info!(target: "gobby.hooks", "hub hook drain consumed stale receipt {id}");
                    Vec::new()
                }
                ReceiptAckOutcome::Refused => {
                    refused = true;
                    return Ok(false);
                }
                ReceiptAckOutcome::Unknown | ReceiptAckOutcome::Failed => return Ok(false),
            };
            self.check_periodic(attempt)?;
            self.mark_acknowledged(&carriers, id).await.fatal()?;
            self.check_periodic(attempt)?;
            Ok(true)
        }.await;
        let consume = matches!(marked, Ok(true));
        // The claim's file work stays off the async threads. Dropping it restores the
        // receipt in place.
        tokio::task::spawn_blocking(move || {
            if consume {
                hook_spool::remove_if_present(&claim.path)?;
                File::open(claim.path.parent().context("claim has no parent")?)?.sync_all()?;
            }
            drop(claim);
            Ok::<_, anyhow::Error>(())
        })
        .await?
        .fatal()?;
        if refused {
            // Ruling 682211bb keeps a refused receipt unmarked. The refusal is final at this
            // generation, so the file leaves the inbox rather than being retried every pass.
            let quarantined = quarantine(path, "receipt_refused", identity).await?;
            tracing::warn!(
                target: "gobby.hooks",
                event = "hook_receipt_refused",
                envelope_id = id,
                quarantined,
                "hub hook drain refused receipt"
            );
        }
        marked
    }

    async fn mark_acknowledged(&self, carriers: &[String], id: &str) -> Result<()> {
        for carrier in carriers {
            self.ledger.mark_acknowledged(carrier).await?;
        }
        self.ledger.mark_acknowledged(id).await?;
        Ok(())
    }
}

impl NativeRecoveryStep for HubInboxDrain {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            // The driver runs this step only for the slot's owner, so this is the arm.
            *barrier::locked(&self.core.periodic) = periodic::PeriodicState::default();
            self.core.armed.store(true, Ordering::Release);
            self.barrier(
                input.restart_horizon_ms,
                self.core.timing.budget,
                self.core.timing.hard_limit,
                self.core.timing.poll,
            )
            .await
            .map(StepOutput::Drain)
        })
    }
}

fn ordinary(error: impl std::fmt::Display) -> HookError {
    HookError::Ordinary {
        message: format!("hub hook drain: {error}"),
    }
}

/// A filename timestamp at or after the horizon; a name without one is residue.
fn is_live(path: &Path, horizon_ms: i64) -> bool {
    envelope_timestamp_ms_from_inbox_path(path).is_some_and(|ms| ms >= i128::from(horizon_ms))
}

/// Python `load_envelope`'s checks after the parse.
fn shape(envelope: &Value) -> Option<Shape<'_>> {
    let map = envelope.as_object()?;
    if map.get("schema_version").and_then(Value::as_f64) != Some(1.0) {
        return None;
    }
    if map.get("kind").and_then(Value::as_str) == Some("delivery-receipt") {
        let receipt_id = text(map.get("receipt_id")).filter(|id| !id.is_empty())?;
        let generation = map
            .get("delivery_generation")
            .and_then(Value::as_i64)
            .filter(|generation| *generation >= 1)?;
        return Some(Shape::Receipt {
            receipt_id,
            generation,
        });
    }
    (truthy(map.get("hook_type")) && truthy(map.get("source"))).then_some(Shape::Hook)
}

/// Python truthiness of a JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

/// The replay fence's named session: the any-case session header, then the terminal context.
fn named_session(envelope: &Map<String, Value>) -> Option<&str> {
    header(envelope, SESSION_HEADER).or_else(|| {
        nonempty(
            envelope
                .get("input_data")
                .and_then(|data| data.get("terminal_context"))
                .and_then(|context| context.get("gobby_session_id")),
        )
    })
}

/// The first non-empty value of header `name` in any ASCII case.
fn header<'a>(envelope: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    envelope
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers.iter().find_map(|(key, value)| {
                key.eq_ignore_ascii_case(name)
                    .then(|| nonempty(Some(value)))
                    .flatten()
            })
        })
}

/// What an adapter timeout holds for the rest of the pass.
fn session_key(envelope: &Map<String, Value>) -> Option<&str> {
    named_session(envelope).or_else(|| provider_session_id(envelope.get("input_data")))
}

pub(crate) fn provider_session_id(input_data: Option<&Value>) -> Option<&str> {
    let data = input_data?.as_object()?;
    PROVIDER_SESSION_KEYS
        .iter()
        .find_map(|key| nonempty(data.get(*key)))
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn nonempty(value: Option<&Value>) -> Option<&str> {
    text(value).filter(|text| !text.is_empty())
}

/// Returns Python's stranded receipt claims (`<ack>.json.<owner>.claimed.tmp`) to their
/// public names. A newer file already at the name wins and the claim is dropped. This
/// assumes no live Python process sweeps this inbox; the caller holds the drain lock. A claim
/// that cannot be restored stays where it is, and the pass goes on.
fn restore_python_claims(inbox: &Path) -> io::Result<()> {
    let mut changed = false;
    for entry in hook_spool::directory(inbox)? {
        match entry.and_then(|entry| restore_python_claim(inbox, &entry.path())) {
            Ok(restored) => changed |= restored,
            Err(error) => tracing::warn!(
                target: "gobby.hooks",
                "hub hook drain leaving a stranded receipt claim: {error}"
            ),
        }
    }
    if changed {
        File::open(inbox)?.sync_all()?;
    }
    Ok(())
}

/// Answers whether `path` was a Python receipt claim, now restored or dropped.
fn restore_python_claim(inbox: &Path, path: &Path) -> io::Result<bool> {
    let Some((original, owner)) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(PYTHON_CLAIM_SUFFIX))
        .and_then(|stem| stem.rsplit_once('.'))
    else {
        return Ok(false);
    };
    if !original.ends_with(".json")
        || owner.is_empty()
        || !owner.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !fs::symlink_metadata(path)?.is_file()
    {
        return Ok(false);
    }
    match fs::hard_link(path, inbox.join(original)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    hook_spool::remove_if_present(path)?;
    Ok(true)
}

/// No test races the hub drain's spool boundaries.
fn boundary(_path: &Path, _boundary: &'static str) {}

async fn unlink(path: &Path, identity: &SpoolIdentity) -> Result<bool> {
    hook_spool::unlink(path, identity, boundary).await
}

/// Answers whether the file moved to quarantine; a lost or replaced file did not.
async fn quarantine(path: &Path, reason: &'static str, identity: &SpoolIdentity) -> Result<bool> {
    hook_spool::quarantine(path, reason, identity, boundary).await
}
