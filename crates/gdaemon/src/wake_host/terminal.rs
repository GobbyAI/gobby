//! Local terminal wakes: the one verified-submit lease a wake holds on its bound pane, the
//! composer and turn reads under it, focus holds, and the guarded write.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use chrono::Utc;
use gobby_agents::attention::{AttentionStore, AttentionTransition};
use gobby_agents::host::{
    AttentionHost, ComposerActivity, ComposerState, ForegroundProcess, GuardedWake, WakeEffect,
    WakeRoute, WakeTerminal, WakeWrite,
};
use gobby_agents::messaging::wake::{PANE_NO_WAKES, WAKE_PROMPT};
use gobby_agents::watchdog_recovery::Applied;
use gobby_agents::watchdog_recovery::provider::{SpawnedCapacityEpisode, SpawnedCapacityWriter};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{RepositoryError, State, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerProbe, SpawnWakeOutcome, VerifiedSubmitLease, VerifiedSubmitOutcome,
    VerifiedSubmitRequest, VerifiedWrite, VerifiedWriteGuard, retire_spawned_wake_in,
    spawned_wake_pending,
};
use gobby_terminals::write::{Coordinator, Refusal, Stage};
use gobby_terminals::ws::TerminalHandle;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{NativeAttentionHost, TARGET};
use crate::run_terminal::RunHost;

pub(crate) mod launch;

const CAPACITY_RETRY_PROMPT: &str = "Continue working on your task. When your work is complete, call \
    gobby-agents:end_agent_run with current_state and next_steps to end this agent run.";

#[cfg(test)]
#[path = "terminal/tests.rs"]
mod tests;

/// Python's open-turn fingerprint for a transcript turn in flight (wake_activity.py).
const TURN_OPEN: &str = "transcript-turn-open";
/// The verified-submit action of a live wake; each session's wake is its own entry.
const ACTION: &str = "live_wake";
const UNCONFIRMED: &str = "send_keys_target_unconfirmed";
/// Python's COMPOSER_BLOCKED_REASON and ATTENTION_BLOCKS (composer_attention.py:23-25).
const COMPOSER_BLOCKED: &str = "composer_blocked";
const WAKE_SUBMIT_UNCERTAIN: &str = "wake_submit_uncertain";

fn wake_action(session: Uuid) -> String {
    format!("{ACTION}:{session}")
}

pub(crate) async fn retire_wake_submission_in(
    tx: &Transaction<'_>,
    attention: Option<&AttentionStore>,
    terminal: Uuid,
    session: Uuid,
    human_enter_at: Option<f64>,
) -> Result<bool, RepositoryError> {
    let action = wake_action(session);
    if !retire_spawned_wake_in(tx, terminal, session, &action, human_enter_at).await? {
        return Ok(false);
    }
    AttentionStore::clear_reason_in(
        tx,
        attention,
        &format!("session:{session}"),
        WAKE_SUBMIT_UNCERTAIN,
    )
    .await?;
    Ok(true)
}

/// Whether a session's transcript shows a turn in flight. `None` when it cannot be read.
pub trait TurnProbe: Send + Sync {
    fn turn_open(&self, session: Uuid) -> BoxFut<'_, Option<bool>>;

    fn capacity_current<'a>(
        &'a self,
        _session: Uuid,
        _episode: &'a SpawnedCapacityEpisode<'_>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
}

/// What runs in a pane's foreground. A read failure answers unconfirmed.
pub trait PaneForeground: Send + Sync {
    fn foreground<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, ForegroundProcess>;
}

/// The terminal write route as one wake finds it. Each lease lifetime publishes its own, so a
/// wake resolves it when it locks its pane.
pub trait TerminalRoute: Send + Sync {
    /// `None` while no write route is published: the wake answers unconfirmed.
    fn resolve(&self) -> Option<ResolvedRoute>;

    fn capture_launch_route(
        &self,
    ) -> Option<(Arc<Coordinator>, gobby_terminals::write_api::Fence)> {
        None
    }
}

/// A published write route's coordinator, with the registry it was built with.
#[derive(Clone)]
pub struct ResolvedRoute {
    pub coordinator: Arc<Coordinator>,
    /// Focus and viewers.
    pub leases: Arc<Registry>,
}

/// The terminal services a local wake writes through. Without them, or while no write route is
/// published, a local terminal wake answers `send_keys_target_unconfirmed`.
pub struct TerminalHandles {
    pub route: Arc<dyn TerminalRoute>,
    pub ledger: Arc<Mutex<ComposerLedger>>,
    pub probe: Arc<dyn ComposerProbe>,
    pub turn: Arc<dyn TurnProbe>,
    pub foreground: Arc<dyn PaneForeground>,
    pub attention: Arc<AttentionStore>,
    /// The terminal host an attention answer reads its prompt from.
    pub screen: Arc<dyn RunHost>,
    /// The bound terminal lease, whose effects name a machine's owner.
    pub lease: Arc<TerminalHandle>,
}

impl TerminalHandles {
    /// Python's `probe_terminal_activity`: the composer ledger and the transcript turn. A
    /// turn that cannot be read leaves the composer unknown.
    pub(super) async fn activity(&self, terminal: Uuid, session: Uuid) -> ComposerActivity {
        let mut activity = self.composer(terminal).await;
        match self.turn.turn_open(session).await {
            Some(true) => activity.open_turn_fingerprint = Some(TURN_OPEN.to_owned()),
            Some(false) => {}
            None => activity.state = ComposerState::Unknown,
        }
        activity
    }

    /// The ledger's delivery read, mapped as composer_ledger.py:215-228 maps it.
    async fn composer(&self, terminal: Uuid) -> ComposerActivity {
        let read = self
            .ledger
            .lock()
            .await
            .read_for_delivery(&terminal.to_string());
        let (state, blocked_reason) = match read {
            ComposerRead::Empty => (ComposerState::Empty, None),
            ComposerRead::Draft { cursor_only } => {
                (ComposerState::Draft, cursor_only.then_some("cursor"))
            }
            ComposerRead::Held {
                text: Some(text),
                unsubmitted,
            } => (ComposerState::Held { text, unsubmitted }, None),
            ComposerRead::Held { text: None, .. } => (ComposerState::Unknown, None),
            ComposerRead::Blocked(reason) => (ComposerState::Unknown, Some(block_name(reason))),
        };
        ComposerActivity {
            state,
            blocked_reason: blocked_reason.map(str::to_owned),
            open_turn_fingerprint: None,
        }
    }
}

fn block_name(reason: BlockReason) -> &'static str {
    match reason {
        BlockReason::Gap => "gap",
        BlockReason::Interrupt => "interrupt",
        BlockReason::ProviderLimit => "provider_limit",
        BlockReason::Untracked => "untracked",
    }
}

/// What makes a pane the same pane: its terminal, host, locator, attempt and process.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PaneIdentity {
    id: Uuid,
    machine_id: Uuid,
    host_epoch: Option<String>,
    locator_key: Option<String>,
    attempt_generation: i32,
    process: Option<Value>,
}

impl PaneIdentity {
    pub(super) fn of(terminal: &Terminal) -> Self {
        Self {
            id: terminal.id,
            machine_id: terminal.machine_id,
            host_epoch: terminal.host_epoch.clone(),
            locator_key: terminal.locator_key.clone(),
            attempt_generation: terminal.attempt_generation,
            process: terminal.process.clone(),
        }
    }

    /// `terminal` is this pane, live: no replacement attempt, process, host or locator.
    pub(super) fn is_live(&self, terminal: &Terminal) -> bool {
        terminal.state == State::Live
            && terminal.id == self.id
            && terminal.machine_id == self.machine_id
            && terminal.host_epoch == self.host_epoch
            && terminal.locator_key == self.locator_key
            && terminal.attempt_generation == self.attempt_generation
            && terminal.process == self.process
    }
}

impl NativeAttentionHost {
    /// Takes the terminal's verified-submit lease, then proves the row is a live terminal on
    /// this machine. A focus replay passes `withheld`, the pane its wake was withheld from:
    /// the row must still be that pane, and every write of the lock keeps that authority.
    pub(super) async fn lock_local(
        &self,
        terminal_id: &str,
        withheld: Option<PaneIdentity>,
    ) -> Option<LocalWake<'_>> {
        let handles = self.terminal.as_ref()?;
        let id: Uuid = terminal_id.parse().ok()?;
        let ResolvedRoute {
            coordinator,
            leases,
        } = handles.route.resolve()?;
        let lease = coordinator.lock_verified_submit_shared(id).await;
        let terminal = match self
            .pool
            .read_snapshot(async |tx| gobby_terminals::repository::get(tx, id).await)
            .await
        {
            Ok(terminal) => terminal?,
            Err(error) => {
                tracing::warn!(target: TARGET, terminal = %id, %error, "wake terminal read failed");
                return None;
            }
        };
        let live = terminal.state == State::Live && terminal.machine_id == self.machine_id;
        (live && withheld.as_ref().is_none_or(|pane| pane.is_live(&terminal))).then_some(
            LocalWake {
                host: self,
                handles,
                leases,
                lease,
                terminal,
                withheld,
            },
        )
    }

    /// Remembers `session` against `terminal` first, then reads focus, so a release cannot
    /// slip between the two. Without focus the hold is dropped again. The hold keeps the pane
    /// the wake was withheld from; a replay withheld again keeps the pane its wake first was.
    async fn hold_if_focused(
        &self,
        leases: &Registry,
        terminal: &Terminal,
        withheld: Option<&PaneIdentity>,
        session: Uuid,
    ) -> bool {
        let pane = withheld
            .cloned()
            .unwrap_or_else(|| PaneIdentity::of(terminal));
        let mut holds = self.focus_holds.lock().await;
        holds.entry(terminal.id).or_default().insert(session, pane);
        if leases.focus_held(terminal.id).await {
            return true;
        }
        if let Some(sessions) = holds.get_mut(&terminal.id) {
            sessions.remove(&session);
            if sessions.is_empty() {
                holds.remove(&terminal.id);
            }
        }
        false
    }
}

/// One wake's hold on its bound local pane.
pub(super) struct LocalWake<'a> {
    host: &'a NativeAttentionHost,
    handles: &'a TerminalHandles,
    /// The registry of the route the lease was taken on.
    leases: Arc<Registry>,
    lease: VerifiedSubmitLease<'static>,
    /// The row as the lease found it.
    terminal: Terminal,
    /// For a focus replay, the pane its wake was withheld from.
    withheld: Option<PaneIdentity>,
}

impl NativeAttentionHost {
    async fn retry_spawned_capacity(
        &self,
        session: Uuid,
        run: Uuid,
        terminal_id: Uuid,
        action_key: &str,
        episode: &SpawnedCapacityEpisode<'_>,
    ) -> Option<Applied> {
        let terminal = terminal_id.to_string();
        let locked = self.lock_local(&terminal, None).await?;
        let state = self.read_state(session).await.ok()??;
        if state.spawned_run_id != Some(run) || state.route != WakeRoute::LocalTerminal(terminal) {
            return None;
        }
        if !locked.handles.turn.capacity_current(session, episode).await {
            return None;
        }
        let activity = locked.handles.activity(locked.terminal.id, session).await;
        let wake =
            GuardedWake::spawned_recovery(session, &state, &activity, CAPACITY_RETRY_PROMPT)?;
        let request = VerifiedSubmitRequest {
            terminal_id,
            action_key: action_key.to_owned(),
            idempotency_key: action_key.to_owned(),
            text: CAPACITY_RETRY_PROMPT.to_owned(),
        };
        let guard = WakeGuard {
            host: self,
            handles: locked.handles,
            leases: &locked.leases,
            wake: &wake,
            locked: PaneIdentity::of(&locked.terminal),
            withheld: None,
            text: CAPACITY_RETRY_PROMPT,
            action_key,
            spawned_run: Some(run),
            capacity_episode: Some(episode),
            enter_only: false,
            admitted: AtomicBool::new(false),
            refusal: StdMutex::new(None),
        };
        Some(
            match locked
                .lease
                .submit_spawned_capacity(request, run, session, &guard)
                .await
            {
                Ok(SpawnWakeOutcome::Delivered) => Applied::Acknowledged,
                Ok(SpawnWakeOutcome::Withheld) => Applied::Refused,
                Ok(SpawnWakeOutcome::Quarantined) | Err(_) => Applied::Undelivered,
            },
        )
    }
}

impl SpawnedCapacityWriter for NativeAttentionHost {
    fn submit_capacity<'a>(
        &'a self,
        run: Uuid,
        session: Uuid,
        terminal: Uuid,
        action_key: &'a str,
        episode: &'a SpawnedCapacityEpisode<'_>,
    ) -> BoxFut<'a, Applied> {
        Box::pin(async move {
            self.retry_spawned_capacity(session, run, terminal, action_key, episode)
                .await
                .unwrap_or(Applied::Refused)
        })
    }
}

impl WakeTerminal for LocalWake<'_> {
    fn activity(&mut self, session: Uuid) -> BoxFut<'_, ComposerActivity> {
        Box::pin(async move {
            let mut activity = self.handles.activity(self.terminal.id, session).await;
            if gobby_terminals::write::has_pending_launch_prompt(&self.terminal) {
                activity.state = ComposerState::Unknown;
                activity.blocked_reason = Some("launch_prompt_pending".into());
            }
            activity
        })
    }

    fn sync_composer_attention<'a>(
        &'a mut self,
        session: Uuid,
        blocked_reason: Option<&'a str>,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let attention = &self.handles.attention;
            if let Err(error) =
                sync_attention(&self.host.pool, attention, session, blocked_reason).await
            {
                tracing::warn!(target: TARGET, %session, %error, "composer attention sync failed");
            }
        })
    }

    fn hold_if_focused(&mut self, session: Uuid) -> BoxFut<'_, bool> {
        Box::pin(self.host.hold_if_focused(
            &self.leases,
            &self.terminal,
            self.withheld.as_ref(),
            session,
        ))
    }

    fn foreground(&mut self) -> BoxFut<'_, ForegroundProcess> {
        self.handles.foreground.foreground(&self.terminal)
    }

    fn write<'a>(&'a mut self, request: GuardedWake<'a>) -> BoxFut<'a, WakeEffect> {
        Box::pin(async move {
            let (text, wipe) = match request.effect() {
                WakeWrite::Prompt(prompt) => (prompt, false),
                WakeWrite::WipeThenPrompt { prompt, .. } => (prompt, true),
                WakeWrite::EnterOnly => (WAKE_PROMPT, false),
            };
            let session = request.session();
            let action_key = wake_action(session);
            let enter_only = matches!(request.effect(), WakeWrite::EnterOnly);
            let pending = spawned_wake_pending(&self.terminal, &action_key);
            let spawned_run = request
                .spawned_run_id()
                .filter(|_| text == WAKE_PROMPT && (wipe || pending));
            let guard = WakeGuard {
                host: self.host,
                handles: self.handles,
                leases: &self.leases,
                wake: &request,
                locked: PaneIdentity::of(&self.terminal),
                withheld: self.withheld.clone(),
                text,
                action_key: &action_key,
                spawned_run,
                capacity_episode: None,
                enter_only,
                admitted: AtomicBool::new(false),
                refusal: StdMutex::new(None),
            };
            let submit = VerifiedSubmitRequest {
                terminal_id: self.terminal.id,
                action_key: action_key.clone(),
                idempotency_key: action_key.clone(),
                text: text.to_owned(),
            };
            let submitted = if spawned_run.is_some() {
                match self
                    .lease
                    .submit_spawned_wake(submit, &guard, enter_only)
                    .await
                {
                    Ok(SpawnWakeOutcome::Quarantined) => {
                        if let Err(error) = sync_attention(
                            &self.host.pool,
                            &self.handles.attention,
                            session,
                            Some(WAKE_SUBMIT_UNCERTAIN),
                        )
                        .await
                        {
                            tracing::warn!(%error, %session, "failed to raise wake submission attention");
                        }
                        return WakeEffect::Refused(WAKE_SUBMIT_UNCERTAIN);
                    }
                    outcome => outcome.map(|outcome| outcome == SpawnWakeOutcome::Delivered),
                }
            } else if pending {
                return WakeEffect::Refused(WAKE_SUBMIT_UNCERTAIN);
            } else {
                self.lease
                    .submit(submit, &*self.handles.probe, Some(&guard))
                    .await
                    .map(|outcome| outcome == VerifiedSubmitOutcome::Verified)
            };
            let refusal = *guard.refusal.lock().unwrap_or_else(PoisonError::into_inner);
            match submitted {
                Ok(true) => WakeEffect::Delivered(Utc::now()),
                // The policy may stop Enter after Paste. Verified submit keeps
                // the receipt for the held text, and the mailbox stays queued.
                _ if refusal == Some(PANE_NO_WAKES) => WakeEffect::Refused(PANE_NO_WAKES),
                // The first write failed before reaching the pane and its entry was cleared.
                Err(Refusal::Write(failure)) if failure.stage == Stage::None => {
                    WakeEffect::Failed("terminal_write_failed")
                }
                // A write may have landed: the ledger and its entry stay for an Enter alone.
                _ if guard.admitted.load(Ordering::SeqCst) => WakeEffect::Indeterminate,
                _ => WakeEffect::Refused(refusal.unwrap_or("composer_unconfirmed")),
            }
        })
    }
}

/// Rechecks the wake's whole authority immediately before each physical write.
struct WakeGuard<'w, 'a> {
    host: &'w NativeAttentionHost,
    handles: &'w TerminalHandles,
    leases: &'w Registry,
    wake: &'w GuardedWake<'a>,
    /// The pane as the lease found it.
    locked: PaneIdentity,
    /// For a focus replay, the pane its wake was withheld from.
    withheld: Option<PaneIdentity>,
    text: &'w str,
    action_key: &'w str,
    spawned_run: Option<Uuid>,
    capacity_episode: Option<&'w SpawnedCapacityEpisode<'a>>,
    enter_only: bool,
    /// Set once any write was let through.
    admitted: AtomicBool,
    /// Why the last check refused.
    refusal: StdMutex<Option<&'static str>>,
}

impl WakeGuard<'_, '_> {
    async fn check(&self, terminal: &Terminal, write: VerifiedWrite) -> Result<(), &'static str> {
        let session = self.wake.session();
        let current = self
            .host
            .read_state(session)
            .await
            .map_err(|_| UNCONFIRMED)?;
        self.wake
            .revalidate(current.as_ref(), self.wake.activity())?;
        // Write authority is the row's own binding: a terminal-context route only names it.
        if !self.locked.is_live(terminal)
            || self
                .withheld
                .as_ref()
                .is_some_and(|pane| !pane.is_live(terminal))
            || terminal.session_id != Some(session)
        {
            return Err(UNCONFIRMED);
        }
        if self.leases.focus_held(terminal.id).await {
            return Err("pane_focused");
        }
        match self.handles.foreground.foreground(terminal).await {
            ForegroundProcess::AgentCli => {}
            ForegroundProcess::BareShell => return Err("send_keys_target_bare_shell"),
            ForegroundProcess::Unconfirmed => return Err(UNCONFIRMED),
        }
        // A fresh, read-only turn reading per write: only a settled turn takes input.
        if self.handles.turn.turn_open(session).await != Some(false) {
            return Err("composer_unconfirmed");
        }
        let admitted = if let Some(run_id) = self.spawned_run.filter(|_| !self.enter_only) {
            if self.capacity_episode.is_some() {
                let managed = self
                    .host
                    .pool
                    .read_snapshot(async |tx| {
                        tx.query_opt(
                            "SELECT 1 FROM agent_runs WHERE id = $1 AND status = 'running'
                           AND (resume_metadata_json IS NULL OR
                                (jsonb_typeof(resume_metadata_json) = 'object'
                                 AND resume_metadata_json ->> 'execution_mode'
                                     IS DISTINCT FROM 'interactive'))",
                            &[&run_id],
                        )
                        .await
                    })
                    .await
                    .map_err(|_| UNCONFIRMED)?
                    .is_some();
                if !managed {
                    return Err(UNCONFIRMED);
                }
            }
            terminal.agent_run_id == Some(run_id)
                && current.as_ref().and_then(|state| state.spawned_run_id) == Some(run_id)
                && matches!(
                    write,
                    VerifiedWrite::Drain | VerifiedWrite::Paste | VerifiedWrite::Enter
                )
        } else {
            let composer = self.handles.composer(terminal.id).await;
            if let Some(run_id) = self.spawned_run
                && (terminal.agent_run_id != Some(run_id)
                    || current.as_ref().and_then(|state| state.spawned_run_id) != Some(run_id))
            {
                return Err(UNCONFIRMED);
            }
            match write {
                // Only the empty composer the dispatcher saw takes the text.
                VerifiedWrite::Paste => {
                    composer.state == ComposerState::Empty && composer == *self.wake.activity()
                }
                // Only this wake's own held, unsubmitted text takes its Enter.
                VerifiedWrite::Enter | VerifiedWrite::ResumeEnter => {
                    composer.blocked_reason.is_none()
                        && matches!(
                            &composer.state,
                            ComposerState::Held { text, unsubmitted: true } if text == self.text
                        )
                        && terminal.unresolved_writes.get(self.action_key).is_some()
                }
                VerifiedWrite::Drain | VerifiedWrite::Control => false,
            }
        };
        if !admitted {
            return Err("composer_unconfirmed");
        }
        // Replay scopes its original lease through the dispatcher. Verify it again after
        // the composer and foreground probes, at the verified submit's per-write boundary.
        if FenceCapture::current_for(&self.host.pool)
            .is_some_and(|fence| fence.is_armed_for(&self.host.pool))
        {
            self.host
                .pool
                .fenced_transaction(None, async |_| Ok::<_, TransactionError>(()))
                .await
                .map_err(|_| "wake_lease_lost")?;
        }
        // Policy can change while the foreground, turn and composer probes run.
        let current = self
            .host
            .read_state(session)
            .await
            .map_err(|_| UNCONFIRMED)?;
        self.wake
            .revalidate(current.as_ref(), self.wake.activity())?;
        if let Some(episode) = self.capacity_episode
            && !self.handles.turn.capacity_current(session, episode).await
        {
            return Err("capacity_episode_changed");
        }
        Ok(())
    }
}

impl VerifiedWriteGuard for WakeGuard<'_, '_> {
    fn composer_ledger(&self) -> Option<Arc<Mutex<ComposerLedger>>> {
        Some(Arc::clone(&self.handles.ledger))
    }

    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match self.check(terminal, write).await {
                Ok(()) => {
                    self.admitted.store(true, Ordering::SeqCst);
                    true
                }
                Err(reason) => {
                    *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
                    false
                }
            }
        })
    }
}

/// Python's `sync_composer_attention` (composer_attention.py:34-80): an interactive seat's
/// item is raised while a gap, an interrupt or a cursor key withholds its wake, and retired
/// otherwise. Another blocked item naming the seat is left alone.
async fn sync_attention(
    pool: &Pool,
    store: &AttentionStore,
    session: Uuid,
    block: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let entry_id = format!("session:{session}");
    let client = pool.get().await?;
    let Some(seat) = client
        .query_opt(
            "SELECT COALESCE(s.agent_depth, 0),
                    CASE WHEN s.seq_num IS NULL THEN s.id::text
                         ELSE COALESCE(NULLIF(btrim(p.name), ''), s.project_id::text)
                              || '#' || s.seq_num END
             FROM sessions s LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = $1",
            &[&session],
        )
        .await?
    else {
        return Ok(());
    };
    let depth: i32 = seat.try_get(0)?;
    let uncertain = block == Some(WAKE_SUBMIT_UNCERTAIN);
    if (depth != 0) != uncertain {
        return Ok(());
    }
    let reason = if uncertain {
        WAKE_SUBMIT_UNCERTAIN
    } else {
        COMPOSER_BLOCKED
    };
    let seat_ref: String = seat.try_get(1)?;
    let current = client
        .query_opt(
            "SELECT attention_id, state, reason, fingerprint FROM attention_states
             WHERE entry_id = $1",
            &[&entry_id],
        )
        .await?;
    drop(client);
    let current = current
        .map(|row| -> Result<_, tokio_postgres::Error> {
            let id: String = row.try_get(0)?;
            let state: Option<String> = row.try_get(1)?;
            let reason: Option<String> = row.try_get(2)?;
            let fingerprint: Option<String> = row.try_get(3)?;
            Ok((id, state, reason, fingerprint))
        })
        .transpose()?;
    let ours = current
        .as_ref()
        .is_some_and(|(_, _, current_reason, _)| current_reason.as_deref() == Some(reason));
    let cause = match block {
        Some("cursor") => "a cursor or control key",
        Some("gap") => "a terminal host event gap",
        Some("interrupt") => "an interrupt",
        Some(WAKE_SUBMIT_UNCERTAIN) => "an uncertain wake submission",
        _ => {
            if let Some((id, _, _, fingerprint)) = current.as_ref().filter(|_| ours) {
                store
                    .transition(AttentionTransition {
                        entry_id: &entry_id,
                        expected_attention_id: Some(id),
                        expected_fingerprint: fingerprint.as_deref(),
                        ..AttentionTransition::default()
                    })
                    .await?;
            }
            return Ok(());
        }
    };
    if !ours
        && current
            .as_ref()
            .is_some_and(|(_, state, _, _)| state.as_deref() == Some("blocked"))
    {
        return Ok(());
    }
    let block = block.unwrap_or_default();
    let fingerprint = format!("{reason}:{block}");
    let payload = json!({
        "label": if uncertain { "Wake submission uncertain" } else { "Composer blocked" },
        "message": format!(
            "Check pane has no draft; run release_composer(session_id=\"{seat_ref}\"). \
             A wake is withheld after {cause} left its composer unconfirmed."
        ),
    });
    let session_id = session.to_string();
    store
        .transition(AttentionTransition {
            entry_id: &entry_id,
            session_id: Some(&session_id),
            state: Some("blocked"),
            reason: Some(reason),
            kind: Some("actionable"),
            fingerprint: Some(&fingerprint),
            payload: Some(&payload),
            expected_attention_id: current.as_ref().map(|(id, _, _, _)| id.as_str()),
            ..AttentionTransition::default()
        })
        .await?;
    Ok(())
}
