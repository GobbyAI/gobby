//! The agent monitor's `trust-prompts`, `approval-prompts`, `queued-continuation-prompts` and
//! `periodic-enters` steps (#27256). Dormant until their cut is made active.
//!
//! They read the panes of this machine's active runs and type the keys that Python types
//! (`src/gobby/agents/terminal_prompt_monitor.py`).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_agents::attention::AttentionTransition;
use gobby_agents::capture::HOST_DEADLINE;
use gobby_agents::turn::{
    DatabaseTurnReducer, TurnError, TurnEvidence, TurnReducer, WaitResolution,
};
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_sessions::status_sink_from;
use gobby_terminals::control::ControlError;
use gobby_terminals::repository::{self, RepositoryError, State};
use gobby_terminals::write::{Kind, Origin, Outcome, Step, WriteRequest};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::run_lease::RunLease;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::pane_detection::{
    ComposerState, IdleDetector, ManifestSet, PROMPT_PANE_BYTES, PROMPT_PANE_LINES, PromptDetector,
    PromptKind, RunDetectState, plain_text, py_splitlines,
};
use crate::run_terminal::{RunHost, settled_snapshot_in, slot_is_gone};
use crate::wake_host::TerminalRoute;

mod loop_dismissal;

const TARGET: &str = "gobby.agents";
const PASS_FAILED: &str = "the agent monitor could not read the runs to answer";

const PERIODIC_KEY: &str = "terminals.auto_enter_agent_terminals";
const INTERVAL_KEY: &str = "terminals.auto_enter_agent_interval_seconds";
const APPROVAL_KEY: &str = "terminals.auto_enter_approval_prompts";

/// `list_active` returns no more runs (`_queries.py:477`).
const RUN_LIMIT: i64 = 100;
/// The continuation text and the queued prompt can be separated by status lines.
const QUEUED_PANE_LINES: usize = 30;
/// `COMPOSER_PROBE_LINES` (`idle_detector.py:25`).
const COMPOSER_PANE_LINES: usize = 40;

pub(super) const TRUST: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "trust-prompts",
    Some("agents"),
    false,
    trust_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const LOOP: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "loop-prompts",
    Some("agents"),
    false,
    |context| step(context, Work::Loop),
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const APPROVAL: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "approval-prompts",
    Some("agents"),
    false,
    approval_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const QUEUED_CONTINUATION: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "queued-continuation-prompts",
    Some("agents"),
    false,
    queued_continuation_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const PERIODIC_ENTER: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "periodic-enters",
    Some("agents"),
    false,
    periodic_enters,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// What the prompt steps read panes and type keys through. The steps of one daemon share it.
pub(crate) struct PromptHost {
    pub(crate) route: Arc<dyn TerminalRoute>,
    pub(crate) screen: Arc<dyn RunHost>,
    pub(crate) clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub(crate) memory: PromptMemory,
}

/// What the steps remember of each active run.
#[derive(Default)]
pub(crate) struct PromptMemory(Mutex<HashMap<Uuid, RunMemory>>);

#[derive(Default)]
struct RunMemory {
    /// When a step last typed into the run's pane.
    last_key: Option<Instant>,
    last_loop_answer: Option<Instant>,
    detected: RunDetectState,
}

impl PromptMemory {
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, RunMemory>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Builds the step that answers folder trust prompts.
pub(crate) fn trust_prompts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Trust)
}

/// Builds the step that answers approval prompts.
pub(crate) fn approval_prompts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Approval)
}

/// Builds the step that observes queued continuation prompts.
pub(crate) fn queued_continuation_prompts(
    context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::QueuedContinuation)
}

/// Builds the step that sends the periodic Enter.
pub(crate) fn periodic_enters(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::PeriodicEnter)
}

#[derive(Clone, Copy)]
enum Work {
    Trust,
    Loop,
    Approval,
    QueuedContinuation,
    PeriodicEnter,
}

/// Refuses when any input is missing.
fn step(context: &NativeContext<'_>, work: Work) -> io::Result<Arc<dyn NativeStep>> {
    let refused =
        |what: &str| io::Error::other(format!("answering the agents' prompts requires {what}"));
    let fence = context.fence.ok_or_else(|| refused("a lease fence"))?;
    let family = context.family.ok_or_else(|| refused("a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| refused("the shared serve pool"))?;
    let lease = RunLease::new(Arc::clone(&pool), fence)
        .ok_or_else(|| refused("the serve pool armed with the lease fence"))?;
    let host = family
        .extension::<PromptHost>()
        .ok_or_else(|| refused("the daemon's prompt host"))?;
    let lanes = family
        .extension::<LaneHandles>()
        .ok_or_else(|| refused("the lane handles"))?;
    let loop_effects = if matches!(work, Work::Loop) {
        Some(loop_dismissal::Effects::new(family).ok_or_else(|| refused("the run ending host"))?)
    } else {
        None
    };
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| refused("this machine's id"))?;
    let turns = DatabaseTurnReducer::new(
        Arc::clone(&pool),
        status_sink_from(
            Arc::clone(&lanes.publisher),
            Some(Arc::clone(&lanes.status)),
            Some(Arc::clone(&lanes.activity)),
        ),
    );
    Ok(Arc::new(PromptStep {
        lease,
        prompts: Arc::new(Prompts {
            pool,
            host,
            lanes,
            turns,
            loop_effects,
            config: family.subscribe_config(),
            machine_id,
        }),
        work,
    }))
}

struct PromptStep {
    lease: RunLease,
    prompts: Arc<Prompts>,
    work: Work,
}

impl NativeStep for PromptStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let prompts = Arc::clone(&self.prompts);
        let work = self.work;
        // The lease turns the outcome of a pass that lost it into a failed one.
        Box::pin(self.lease.clone().run(async move {
            let handled = prompts.pass(work).await;
            let error = handled.is_err().then(|| {
                tracing::warn!(target: TARGET, "{PASS_FAILED}");
                PASS_FAILED.to_owned()
            });
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: handled.ok(),
            }
        }))
    }
}

struct Prompts {
    pool: Arc<Pool>,
    host: Arc<PromptHost>,
    lanes: Arc<LaneHandles>,
    turns: DatabaseTurnReducer,
    loop_effects: Option<loop_dismissal::Effects>,
    config: watch::Receiver<ConfigEpoch>,
    machine_id: Uuid,
}

/// An active run with a terminal.
struct Run {
    id: Uuid,
    terminal_id: Uuid,
    provider: String,
}

/// The settings of one pass.
struct Settings {
    periodic: bool,
    interval: Option<Duration>,
    approvals: bool,
}

/// Why one run's pane was not read or typed into. The next pass tries again.
#[derive(Debug)]
enum ProbeError {
    Row,
    /// The terminal's row names no host terminal.
    Unplaced,
    Host(ControlError),
    /// The host did not answer in time.
    Silent,
    Write,
}

impl ProbeError {
    /// A fixed text: a database error can name the hub's address.
    fn kind(&self) -> &'static str {
        match self {
            Self::Row => "row",
            Self::Unplaced => "unplaced",
            Self::Host(ControlError::Host { .. }) => "host_refused",
            Self::Host(_) => "host_unavailable",
            Self::Silent => "host_silent",
            Self::Write => "write",
        }
    }

    /// The host manager owns the signal of an outage.
    fn is_outage(&self) -> bool {
        match self {
            Self::Silent => true,
            Self::Host(error) => !matches!(error, ControlError::Host { .. }),
            Self::Row | Self::Unplaced | Self::Write => false,
        }
    }
}

impl Prompts {
    fn settings(&self) -> Settings {
        let epoch = self.config.borrow();
        let value = |key: &str| {
            epoch
                .active_values
                .get(key)
                .or_else(|| exact_key_default(key))
        };
        // A value of another type, which activation never publishes, types no key.
        let on = |key: &str| value(key).and_then(Value::as_bool).unwrap_or(false);
        Settings {
            periodic: on(PERIODIC_KEY),
            interval: value(INTERVAL_KEY)
                .and_then(Value::as_f64)
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
            approvals: on(APPROVAL_KEY),
        }
    }

    /// Runs one step over the active runs and returns how many it typed into.
    async fn pass(&self, work: Work) -> Result<u64, TransactionError> {
        let settings = self.settings();
        let enabled = match work {
            Work::Trust | Work::Loop => true,
            Work::Approval => settings.approvals,
            Work::QueuedContinuation => settings.periodic,
            Work::PeriodicEnter => settings.periodic && settings.interval.is_some(),
        };
        if !enabled {
            return Ok(0);
        }
        let (runs, manifests) = self.active_runs().await?;
        let now = (self.host.clock)();
        let mut handled = 0;
        for run in &runs {
            if FenceCapture::current_refused() {
                break;
            }
            let manifest = manifests.for_provider(&run.provider);
            let detector = PromptDetector::new(manifest);
            let answered = match work {
                Work::Trust => self.answer_trust(run, &detector).await,
                Work::Loop => self.answer_loop(run, &detector, now).await,
                Work::Approval => self.answer_approval(run, &detector).await,
                Work::QueuedContinuation => self.observe_queued(run, &detector).await,
                Work::PeriodicEnter => {
                    let composer = IdleDetector::new(manifest);
                    self.enter(run, &detector, &composer, &settings, now).await
                }
            };
            match answered {
                Ok(true) => handled += 1,
                Ok(false) => {}
                Err(error) if error.is_outage() => tracing::debug!(
                    target: TARGET,
                    run_id = %run.id,
                    kind = error.kind(),
                    "a prompt probe was skipped"
                ),
                Err(error) => tracing::warn!(
                    target: TARGET,
                    run_id = %run.id,
                    kind = error.kind(),
                    "a prompt probe failed"
                ),
            }
        }
        Ok(handled)
    }

    /// This machine's active runs with a terminal, but for those whose recovery is unresolved,
    /// and the detection manifests of their providers. Forgets the runs that have ended.
    async fn active_runs(&self) -> Result<(Vec<Run>, ManifestSet), TransactionError> {
        let remembered: Vec<Uuid> = self.host.memory.lock().keys().copied().collect();
        let (runs, manifests, active) = self
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT ar.id, ar.terminal_id, ar.provider, dm.content
                         FROM agent_runs ar
                         LEFT JOIN detection_manifests dm ON dm.provider_id = ar.provider
                         WHERE ar.status IN ('queued', 'running', 'pending')
                           AND ar.machine_id = $1
                           AND ar.terminal_id IS NOT NULL
                           AND (ar.resume_metadata_json -> 'reconciliation_pending')
                               IS DISTINCT FROM 'true'::jsonb
                           AND COALESCE(ar.resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                               NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
                         ORDER BY ar.started_at, ar.id
                         LIMIT $2",
                        &[&self.machine_id, &RUN_LIMIT],
                    )
                    .await?;
                let mut runs = Vec::with_capacity(rows.len());
                let mut manifests = HashMap::new();
                for row in &rows {
                    let provider: String = row.try_get(2)?;
                    if let Some(content) = row.try_get::<_, Option<String>>(3)? {
                        manifests.insert(provider.clone(), content);
                    }
                    runs.push(Run {
                        id: row.try_get(0)?,
                        terminal_id: row.try_get(1)?,
                        provider,
                    });
                }
                let active = tx
                    .query(
                        "SELECT id FROM agent_runs
                         WHERE id = ANY($1) AND status IN ('queued', 'running', 'pending')",
                        &[&remembered],
                    )
                    .await?
                    .iter()
                    .map(|row| row.try_get(0))
                    .collect::<Result<Vec<Uuid>, _>>()?;
                Ok((runs, manifests.into_iter().collect::<Vec<_>>(), active))
            })
            .await?;
        {
            let mut memory = self.host.memory.lock();
            for id in remembered.iter().filter(|id| !active.contains(id)) {
                memory.remove(id);
            }
        }
        // A manifest set that could not be built detects nothing, as an absent one.
        let manifests = tokio::task::spawn_blocking(move || ManifestSet::from_rows(&manifests))
            .await
            .unwrap_or_default();
        Ok((runs, manifests))
    }

    async fn answer_trust(
        &self,
        run: &Run,
        detector: &PromptDetector<'_>,
    ) -> Result<bool, ProbeError> {
        if self.recall(run, |memory| memory.detected.was_trust_dismissed()) {
            return Ok(false);
        }
        let Some(pane) = self.read(run, "text", PROMPT_PANE_LINES).await? else {
            return Ok(false);
        };
        if pane.is_empty() || !detector.detect_trust_prompt(&pane) {
            return Ok(false);
        }
        let keys = detector.trust_dismiss_keys(&pane);
        let action = format!("trust-dismiss:{}", run.id);
        if !self.type_keys(run, &action, &keys).await? {
            return Ok(false);
        }
        self.answered(run, RunDetectState::mark_trust_dismissed)
            .await;
        tracing::info!(target: TARGET, run_id = %run.id, "a trust prompt was answered");
        Ok(true)
    }

    async fn answer_approval(
        &self,
        run: &Run,
        detector: &PromptDetector<'_>,
    ) -> Result<bool, ProbeError> {
        let Some(pane) = self.read(run, "text", PROMPT_PANE_LINES).await? else {
            return Ok(false);
        };
        if pane.is_empty()
            || !detector.detect_approval_prompt(&pane)
            || self.recall(run, |memory| {
                memory.detected.was_approval_prompt_dismissed(&pane)
            })
        {
            return Ok(false);
        }
        let action = format!("approval-enter:{}", run.id);
        if !self.type_keys(run, &action, &["enter"]).await? {
            return Ok(false);
        }
        self.answered(run, |detected| {
            detected.mark_approval_prompt_dismissed(&pane);
        })
        .await;
        tracing::info!(target: TARGET, run_id = %run.id, "an approval prompt was answered");
        Ok(true)
    }

    /// Only logs: the periodic Enter submits a queued prompt.
    async fn observe_queued(
        &self,
        run: &Run,
        detector: &PromptDetector<'_>,
    ) -> Result<bool, ProbeError> {
        let pane = self.read(run, "text", QUEUED_PANE_LINES).await?;
        if pane.is_some_and(|pane| detector.detect_queued_continuation_prompt(&pane)) {
            tracing::info!(
                target: TARGET,
                run_id = %run.id,
                "a queued continuation prompt was observed; the input queue stays untouched"
            );
        }
        Ok(false)
    }

    async fn enter(
        &self,
        run: &Run,
        detector: &PromptDetector<'_>,
        composer: &IdleDetector<'_>,
        settings: &Settings,
        now: Instant,
    ) -> Result<bool, ProbeError> {
        let last = self.recall(run, |memory| memory.last_key);
        let waits = last
            .zip(settings.interval)
            .is_some_and(|(last, interval)| now.saturating_duration_since(last) < interval);
        if waits {
            return Ok(false);
        }
        let Some(pane) = self.read(run, "ansi", COMPOSER_PANE_LINES).await? else {
            return Ok(false);
        };
        let plain = plain_text(&pane);
        let lines = py_splitlines(&plain);
        let tail = lines[lines.len().saturating_sub(PROMPT_PANE_LINES)..].join("\n");
        // Enter would confirm the dialog, or submit an operator's unsent draft.
        if confirms_a_dialog(detector, &tail, settings.approvals)
            || composer.composer_read(Some(&pane)).state == ComposerState::Draft
        {
            return Ok(false);
        }
        let action = format!("periodic-enter:{}", run.id);
        if !self.type_keys(run, &action, &["enter"]).await? {
            return Ok(false);
        }
        self.host.memory.lock().entry(run.id).or_default().last_key = Some(now);
        Ok(true)
    }

    fn recall<T: Default>(&self, run: &Run, read: impl FnOnce(&RunMemory) -> T) -> T {
        self.host
            .memory
            .lock()
            .get(&run.id)
            .map_or_else(T::default, read)
    }

    /// The pane's last lines, empty when the host no longer has it (`native_runtime.py:514`).
    /// `None` when the run's terminal is neither pending nor live.
    async fn read(
        &self,
        run: &Run,
        mode: &str,
        lines: usize,
    ) -> Result<Option<String>, ProbeError> {
        let terminal = self
            .pool
            .transaction::<_, RepositoryError, _>(None, async |tx| {
                repository::get(tx, run.terminal_id).await
            })
            .await
            .map_err(|_| ProbeError::Row)?
            .filter(|terminal| matches!(terminal.state, State::Pending | State::Live));
        let Some(terminal) = terminal else {
            return Ok(None);
        };
        let slot = terminal
            .locator
            .as_ref()
            .and_then(|locator| locator.get("host_terminal_id")?.as_str())
            .ok_or(ProbeError::Unplaced)?;
        let read = async {
            let mut control = self.host.screen.open().await?;
            settled_snapshot_in(control.as_mut(), slot, mode, PROMPT_PANE_BYTES, lines).await
        };
        match tokio::time::timeout(HOST_DEADLINE, read).await {
            Ok(Ok(snapshot)) => Ok(Some(snapshot.text)),
            Ok(Err(error)) if slot_is_gone(&error) => Ok(Some(String::new())),
            Ok(Err(error)) => Err(ProbeError::Host(error)),
            Err(_) => Err(ProbeError::Silent),
        }
    }

    /// Types one key sequence and reports whether every key landed. The keys of a longer
    /// sequence carry their own action keys, so a repeated one is not taken for the write that
    /// already moved the selection.
    async fn type_keys(
        &self,
        run: &Run,
        action: &str,
        keys: &[&'static str],
    ) -> Result<bool, ProbeError> {
        let Some(route) = self.host.route.resolve() else {
            return Ok(false);
        };
        for (index, key) in keys.iter().enumerate() {
            let action_key = match keys.len() {
                1 => action.to_owned(),
                _ => format!("{action}:{index}"),
            };
            let outcome = route
                .coordinator
                .write(WriteRequest {
                    terminal_id: run.terminal_id,
                    action_key,
                    origin: Origin::Automatic,
                    step: Step {
                        kind: Kind::Key,
                        payload: (*key).to_owned(),
                        submit: false,
                    },
                    lease: None,
                    idempotency_key: None,
                    fence: None,
                })
                .await
                .map_err(|_| ProbeError::Write)?;
            if outcome != Outcome::Delivered {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Remembers the answer and clears the attention entry it settled.
    async fn answered(&self, run: &Run, mark: impl FnOnce(&mut RunDetectState)) {
        let now = (self.host.clock)();
        {
            let mut memory = self.host.memory.lock();
            let memory = memory.entry(run.id).or_default();
            memory.last_key = Some(now);
            mark(&mut memory.detected);
        }
        if let Err(stage) = self.clear_attention(run).await {
            tracing::warn!(
                target: TARGET,
                run_id = %run.id,
                stage,
                "an answered prompt's attention entry could not be cleared"
            );
        }
    }

    /// Ends the turn wait the prompt opened, then clears exactly the episode that was current
    /// (`attention_tracker.py:159`). An error names the stage that failed.
    async fn clear_attention(&self, run: &Run) -> Result<(), &'static str> {
        let store = &self.lanes.attention;
        let entry_id = format!("run:{}", run.id);
        let current = store
            .snapshot()
            .await
            .map_err(|_| "read")?
            .states
            .into_iter()
            .find(|state| state.entry_id == entry_id);
        if let Some(current) = current {
            let prompted = [PromptKind::Approval, PromptKind::Question]
                .iter()
                .any(|kind| current.reason.as_deref() == Some(kind.as_str()));
            let session = current
                .session_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok());
            if let (true, Some(token), Some(session)) =
                (prompted, current.fingerprint.as_deref(), session)
            {
                self.resolve_wait(session, token)
                    .await
                    .map_err(|_| "wait")?;
            }
            if current.state.is_some() {
                store
                    .transition(AttentionTransition {
                        entry_id: &entry_id,
                        expected_attention_id: Some(&current.attention_id),
                        expected_fingerprint: current.fingerprint.as_deref(),
                        ..AttentionTransition::default()
                    })
                    .await
                    .map_err(|_| "transition")?;
            }
        }
        store
            .clear_metadata(&entry_id)
            .await
            .map(drop)
            .map_err(|_| "metadata")
    }

    async fn resolve_wait(&self, session: Uuid, token: &str) -> Result<(), TurnError> {
        let generation = self
            .turns
            .current(session)
            .await?
            .map(|turn| turn.generation);
        let evidence = TurnEvidence {
            source: "pane.resolved".into(),
            generation,
            provider_turn_key: None,
            request_id: None,
            cursor: None,
            event_time: Utc::now(),
        };
        self.turns
            .resolve_wait(session, token, WaitResolution::Ambiguous, evidence)
            .await
            .map(drop)
    }
}

/// Whether Enter would confirm a known dialog. A question is the user's decision, and an
/// approval is while answering them is off.
fn confirms_a_dialog(detector: &PromptDetector<'_>, pane: &str, approvals: bool) -> bool {
    !pane.is_empty()
        && (detector.detect_trust_prompt(pane)
            || detector.detect_loop_prompt(pane)
            || (!approvals && detector.detect_approval_prompt(pane))
            || detector
                .detect_prompt(pane)
                .is_some_and(|prompt| prompt.kind == PromptKind::Question))
}
