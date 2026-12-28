//! Dormant verified text submission through the terminal write coordinator.

use std::{ops::ControlFlow, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use uuid::Uuid;

use super::{
    AdmittedWrite, BoxFuture, Coordinator, Delivery, DeliveryMode, Kind, Origin, Outcome,
    PromptIdentity, Refusal, RowCheck, Runtime, Stage, Step, Terminal, UNRESOLVED_MAX_ENTRIES,
    UNRESOLVED_MAX_SERIALIZED_BYTES, WriteFailure, WriteRequest, ascii_json_len, fingerprint,
    repository,
};
use crate::write_api::{ActionHold, MAX_PASTE_BYTES};

const ENTER_GAP: Duration = Duration::from_millis(1_500);
const VERIFY_WINDOW: Duration = Duration::from_secs(2);
const VERIFY_POLL: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const TEXT_DELIVERED: &str = "verified_submit_text_delivered";
const LAUNCH_PASTE_DELIVERED: &str = "verified_submit_launch_paste_delivered";
const LAUNCH_ENTER_DELIVERED: &str = "verified_submit_launch_enter_delivered";
const LAUNCH_RESERVED: &str = "reserved";

pub(super) fn is_launch_latch(entry: &Value) -> bool {
    entry["launch_prompt_target"].is_string()
}

pub fn has_pending_launch_prompt(terminal: &Terminal) -> bool {
    terminal
        .unresolved_writes
        .as_object()
        .is_some_and(|writes| writes.values().any(is_launch_latch))
}

pub(super) fn refuse_pending_launch(terminal: &Terminal, origin: Origin) -> Result<(), Refusal> {
    if origin != Origin::Operator && has_pending_launch_prompt(terminal) {
        return Err(Refusal::Write(WriteFailure {
            stage: Stage::None,
            code: "launch_prompt_pending".into(),
            detail: "launch_prompt_pending".into(),
        }));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchPromptMarker {
    Reserved,
    Dispatched,
}

pub fn launch_prompt_marker(terminal: &Terminal, key: &str) -> Option<LaunchPromptMarker> {
    let entry = terminal.unresolved_writes.get(key)?;
    let target = entry.get("launch_prompt_target")?.as_str()?;
    if target == LAUNCH_RESERVED {
        return (entry.as_object()?.len() == 1).then_some(LaunchPromptMarker::Reserved);
    }
    let hash = |text: &str| text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    (hash(target) && hash(entry.get("payload_fingerprint")?.as_str()?))
        .then_some(LaunchPromptMarker::Dispatched)
}

/// Reserve input while the caller holds the exact terminal row lock.
pub async fn reserve_launch_prompt_in(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal: &Terminal,
    key: &str,
) -> Result<(), Refusal> {
    let mut writes = terminal
        .unresolved_writes
        .as_object()
        .cloned()
        .unwrap_or_default();
    if writes.contains_key(key) || writes.values().any(is_launch_latch) {
        return Err(Refusal::IdempotencyConflict);
    }
    writes.insert(key.into(), json!({"launch_prompt_target": LAUNCH_RESERVED}));
    let writes = Value::Object(writes);
    if terminal
        .unresolved_writes
        .as_object()
        .is_some_and(|entries| entries.len() >= UNRESOLVED_MAX_ENTRIES)
        || ascii_json_len(&writes.to_string()) > UNRESOLVED_MAX_SERIALIZED_BYTES
    {
        return Err(Refusal::Capacity);
    }
    repository::set_unresolved_writes(tx, terminal.id, &writes).await?;
    Ok(())
}

/// The caller holds the terminal row lock and has verified its incarnation.
pub async fn clear_launch_reservation_in(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal: &Terminal,
    key: &str,
) -> Result<bool, Refusal> {
    if launch_prompt_marker(terminal, key) != Some(LaunchPromptMarker::Reserved) {
        return Ok(false);
    }
    Ok(repository::resolve_unresolved_write(tx, terminal.id, key).await?)
}

pub(super) async fn resolve_ordinary_write(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal_id: Uuid,
    action_key: &str,
) -> Result<bool, Refusal> {
    let Some(row) = repository::get_for_update(tx, terminal_id).await? else {
        return Ok(false);
    };
    if super::is_launch_latch(&row.unresolved_writes[action_key]) {
        return Err(Refusal::IdempotencyConflict);
    }
    Ok(repository::resolve_unresolved_write(tx, terminal_id, action_key).await?)
}
const MAX_DRAIN_CHARACTERS: usize = 4_096;

/// Remove controls that could escape bracketed paste, preserving multiline text.
pub fn sanitize_launch_prompt(text: &mut String) {
    text.retain(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'));
}

/// Hash the exact sanitized input or the exact prompt from an authenticated receipt.
pub fn launch_prompt_digest(text: &str) -> String {
    fingerprint(text)
}

pub(super) async fn lock_prompt_phase(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    id: Uuid,
) -> Result<Terminal, Refusal> {
    let terminal = repository::get(tx, id)
        .await?
        .ok_or(Refusal::TerminalNotFound(id))?;
    let pinned = tx.execute(
        "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
           || jsonb_build_object('native_spawn_phase', 'prompt', 'native_spawn_prompt_terminal_generation', $5::int)
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3 AND terminal_id = $4
           AND status = 'running' AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt'
           AND resume_metadata_json -> 'native_spawn_prompt_terminal_generation' = to_jsonb($5::int)",
        &[&terminal.agent_run_id, &terminal.session_id, &terminal.machine_id, &terminal.id,
          &terminal.attempt_generation],
    ).await?;
    if pinned != 1 {
        return Err(Refusal::IdempotencyConflict);
    }
    let locked = repository::get_for_update(tx, id)
        .await?
        .ok_or(Refusal::TerminalNotFound(id))?;
    if locked.state != repository::State::Live
        || locked.attempt_generation != terminal.attempt_generation
        || locked.agent_run_id != terminal.agent_run_id
        || locked.session_id != terminal.session_id
        || locked.machine_id != terminal.machine_id
        || locked.project_id != terminal.project_id
    {
        return Err(Refusal::IdempotencyConflict);
    }
    Ok(locked)
}

/// A text submission for a terminal the caller has already authorized.
/// Reuse both keys and the text when resuming an unresolved submission.
pub struct VerifiedSubmitRequest {
    pub terminal_id: Uuid,
    pub action_key: String,
    pub idempotency_key: String,
    pub text: String,
}

pub enum ComposerState {
    Empty,
    /// The entire draft, with no preview truncation or prefix matching.
    Draft(String),
    Unreadable,
}

pub trait ComposerProbe: Send + Sync {
    /// Classify a fresh observation of this terminal's composer.
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState>;
}

#[derive(Clone, Copy)]
pub enum VerifiedWrite {
    Paste,
    Enter,
    ResumeEnter,
    Drain,
}

pub enum ComposerKey {
    Enter,
    EraseLeft(usize),
    KillLeft,
    KillRight,
    Backspace,
    Delete,
}

/// Recheck authority and composer provenance at the point of a guarded write.
pub trait VerifiedWriteGuard: Send + Sync {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFuture<'a, bool>;

    fn composer_ledger(
        &self,
    ) -> Option<Arc<tokio::sync::Mutex<crate::composer_ledger::ComposerLedger>>> {
        None
    }

    /// Observe an admitted dispatch immediately before invoking the writer.
    fn before_dispatch(&self, _write: VerifiedWrite) {}

    /// Dispatch an admitted effect. Owners may fence it across the runtime call.
    /// `None` proves the runtime was never invoked.
    fn dispatch_guarded<'a>(
        &'a self,
        runtime: &'a dyn Runtime,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Option<Result<Delivery, WriteFailure>>> {
        Box::pin(async move {
            Some(
                runtime
                    .write_with_composer(terminal, step, self.composer_ledger())
                    .await,
            )
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifiedSubmitOutcome {
    Verified,
    Unverified,
    ComposerOccupied,
    ComposerUnknown,
}

/// A sequence of verified submit operations for one terminal.
pub struct VerifiedSubmitLease<'a> {
    coordinator: CoordinatorRef<'a>,
    terminal_id: Uuid,
    lock: Arc<tokio::sync::OwnedMutexGuard<()>>,
    action_hold: Option<&'a ActionHold>,
}

/// The coordinator a lease writes through: borrowed, or shared by a caller that resolves the
/// write route per use and so cannot lend it for the lease's lifetime.
enum CoordinatorRef<'a> {
    Borrowed(&'a Coordinator),
    Shared(Arc<Coordinator>),
}

impl CoordinatorRef<'_> {
    fn get(&self) -> &Coordinator {
        match self {
            Self::Borrowed(coordinator) => coordinator,
            Self::Shared(coordinator) => coordinator,
        }
    }
}

impl Coordinator {
    pub async fn clear_launch_prompt_on_exit_in(
        tx: &gobby_core::postgres_pool::Transaction<'_>,
        id: Uuid,
        generation: i32,
    ) -> Result<(), Refusal> {
        let Some(mut row) = repository::get_for_update(tx, id).await? else {
            return Ok(());
        };
        if row.state == repository::State::Exited
            && row.attempt_generation == generation
            && let Some(writes) = row.unresolved_writes.as_object_mut()
        {
            let prior = writes.len();
            writes.retain(|_, entry| !is_launch_latch(entry));
            if writes.len() != prior {
                repository::set_unresolved_writes(tx, id, &row.unresolved_writes).await?;
            }
        }
        Ok(())
    }

    /// Acquire the verified submit lease under a hold from the same write route.
    pub async fn lock_verified_submit_under_hold<'a>(
        &'a self,
        terminal_id: Uuid,
        hold: &'a ActionHold,
    ) -> Result<VerifiedSubmitLease<'a>, Refusal> {
        hold.validate_verified(self, terminal_id)
            .await
            .map_err(|_| Refusal::StaleLease)?;
        let mut lease = self.lock_verified_submit(terminal_id).await;
        hold.validate_verified(self, terminal_id)
            .await
            .map_err(|_| Refusal::StaleLease)?;
        lease.action_hold = Some(hold);
        Ok(lease)
    }

    /// Acquire the same write lock used by the terminal's other composer writers.
    pub async fn lock_verified_submit(&self, terminal_id: Uuid) -> VerifiedSubmitLease<'_> {
        VerifiedSubmitLease {
            coordinator: CoordinatorRef::Borrowed(self),
            terminal_id,
            lock: Arc::new(self.acquire(terminal_id).await),
            action_hold: None,
        }
    }

    /// The same lease, owning a share of the coordinator, for a caller that holds the write
    /// route only as an `Arc`.
    pub async fn lock_verified_submit_shared(
        self: &Arc<Self>,
        terminal_id: Uuid,
    ) -> VerifiedSubmitLease<'static> {
        VerifiedSubmitLease {
            coordinator: CoordinatorRef::Shared(Arc::clone(self)),
            terminal_id,
            lock: Arc::new(self.acquire(terminal_id).await),
            action_hold: None,
        }
    }

    /// Submit or resume under the terminal write lock. Only a positively
    /// observed held copy can receive a bare Enter on retry.
    pub async fn submit_verified(
        &self,
        request: VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        self.lock_verified_submit(request.terminal_id)
            .await
            .submit(request, probe, None)
            .await
    }
}

impl VerifiedSubmitLease<'_> {
    async fn dispatch(
        &self,
        runtime: &Arc<dyn Runtime>,
        terminal: &Terminal,
        step: Step,
        write: VerifiedWrite,
        guard: Option<(&dyn VerifiedWriteGuard, &Terminal)>,
        private_prompt: bool,
    ) -> Option<Result<Delivery, WriteFailure>> {
        if let Some(hold) = self.action_hold {
            hold.validate_write(terminal).await.ok()?;
        }
        if let Some((guard, observed_terminal)) = guard
            && !guard.allows(observed_terminal, write).await
        {
            return None;
        }
        if let Err(failure) = self.coordinator.get().check_authority(Stage::None) {
            return Some(Err(failure));
        }
        let composer = if private_prompt {
            None
        } else {
            guard.and_then(|(guard, _)| guard.composer_ledger())
        };
        let admitted = match self.action_hold {
            Some(hold) => Some(hold.begin_verified().ok()?),
            None => None,
        };
        if let Some((guard, _)) = guard
            && (admitted.is_some() || !matches!(write, VerifiedWrite::Paste))
        {
            guard.before_dispatch(write);
        }
        let shared_receipt =
            matches!(self.coordinator, CoordinatorRef::Shared(_)) && composer.is_some();
        if admitted.is_none() && !shared_receipt {
            if private_prompt {
                return Some(runtime.write_with_composer(terminal, &step, None).await);
            }
            return match guard {
                Some((guard, _)) => {
                    guard
                        .dispatch_guarded(runtime.as_ref(), terminal, &step)
                        .await
                }
                None => Some(runtime.write_with_composer(terminal, &step, None).await),
            };
        }
        let runtime = Arc::clone(runtime);
        let terminal = terminal.clone();
        let lock = Arc::clone(&self.lock);
        // Once admitted, the write owns both the gate effect and the terminal
        // mutex until the runtime returns, even if the submitter goes away.
        let write = async move {
            let _lock = lock;
            let result = runtime
                .write_with_composer(&terminal, &step, composer)
                .await;
            if let Some(admitted) = admitted {
                admitted.finish();
            }
            result
        };
        let task = match self.action_hold {
            Some(hold) => hold.runtime().spawn(write),
            None => tokio::spawn(write),
        };
        Some(task.await.unwrap_or_else(|error| {
            Ok(Delivery::Uncertain {
                detail: format!("verified write task ended: {error}"),
            })
        }))
    }

    /// Submit or resume within this lease's write lock and optional route hold.
    pub async fn submit(
        &self,
        request: VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
        guard: Option<&dyn VerifiedWriteGuard>,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        self.submit_sequence(request, probe, guard, false).await
    }

    /// Send one launch paste and Enter. `Verified` acknowledges both physical writes.
    /// The latch stays in place until the authenticated submit receipt or terminal exit.
    pub async fn submit_launch_prompt(
        &self,
        request: VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
        guard: &dyn VerifiedWriteGuard,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        self.submit_sequence(request, probe, Some(guard), true)
            .await
    }

    async fn submit_sequence(
        &self,
        mut request: VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
        guard: Option<&dyn VerifiedWriteGuard>,
        launch: bool,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        let id = self.terminal_id;
        if request.terminal_id != id {
            return Err(Refusal::IdempotencyConflict);
        }
        let key = request.action_key.as_str();
        let coordinator = self.coordinator.get();
        let terminal = coordinator.require(id).await?;
        if launch {
            if launch_prompt_marker(&terminal, key) != Some(LaunchPromptMarker::Reserved) {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
        } else {
            refuse_pending_launch(&terminal, Origin::Daemon)?;
        }
        if guard.is_some()
            && terminal
                .unresolved_writes
                .get(composer_key_action(key))
                .is_some()
        {
            return Ok(if launch {
                VerifiedSubmitOutcome::Unverified
            } else {
                VerifiedSubmitOutcome::ComposerUnknown
            });
        }
        let delivered_marker = if launch {
            LAUNCH_PASTE_DELIVERED
        } else {
            TEXT_DELIVERED
        };
        let digest = if launch {
            sanitize_launch_prompt(&mut request.text);
            if request.text.is_empty() || request.text.len() > MAX_PASTE_BYTES {
                return Ok(VerifiedSubmitOutcome::ComposerUnknown);
            }
            launch_prompt_digest(&request.text)
        } else {
            fingerprint(
                &json!(["verified-submit", request.idempotency_key, request.text]).to_string(),
            )
        };
        let target = coordinator.verified_submit_target(&terminal);
        let held = if let Some(entry) = terminal.unresolved_writes.get(key).filter(|_| !launch) {
            if entry.get("payload_fingerprint").and_then(Value::as_str) != Some(digest.as_str()) {
                return Err(Refusal::IdempotencyConflict);
            }
            if !allows_enter(entry, &digest, &target) {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
            true
        } else {
            false
        };
        let runtime = coordinator.runtime_for(&terminal)?;
        if held {
            if !matches!(read_composer(probe, &terminal).await, ComposerState::Draft(draft) if draft == request.text)
            {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
        } else {
            match read_composer(probe, &terminal).await {
                ComposerState::Empty => {}
                ComposerState::Draft(_) => return Ok(VerifiedSubmitOutcome::ComposerOccupied),
                ComposerState::Unreadable => return Ok(VerifiedSubmitOutcome::ComposerUnknown),
            }
            let text = Step {
                kind: if launch { Kind::Paste } else { Kind::Text },
                // The guarded path submits only through its separately admitted Enter.
                payload: if guard.is_some() {
                    request.text.clone()
                } else {
                    format!("{}\n", request.text)
                },
                submit: false,
            };
            if launch
                && let Some(guard) = guard
                && !guard.allows(&terminal, VerifiedWrite::Paste).await
            {
                return Ok(VerifiedSubmitOutcome::ComposerUnknown);
            }
            coordinator
                .persist(
                    id,
                    key,
                    Origin::Daemon,
                    Some(&digest),
                    None,
                    launch.then_some(&target),
                )
                .await?;
            match self
                .dispatch(
                    runtime,
                    &terminal,
                    text,
                    VerifiedWrite::Paste,
                    guard.map(|guard| (guard, &terminal)),
                    launch,
                )
                .await
            {
                None => {
                    if launch {
                        return Ok(VerifiedSubmitOutcome::Unverified);
                    }
                    coordinator.clear(id, key).await?;
                    return Ok(VerifiedSubmitOutcome::ComposerUnknown);
                }
                Some(Ok(Delivery::Delivered)) => {}
                Some(Err(failure)) if failure.stage == Stage::None => {
                    if launch {
                        return Ok(VerifiedSubmitOutcome::Unverified);
                    }
                    coordinator.clear(id, key).await?;
                    return Err(Refusal::Write(failure));
                }
                _ => return Ok(VerifiedSubmitOutcome::Unverified),
            }
            if !coordinator
                .remember_verified_submit_delivery(id, key, &digest, &target, delivered_marker)
                .await?
            {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
            sleep(ENTER_GAP).await;
        }

        let Some(current) = coordinator.load(id).await? else {
            return Ok(VerifiedSubmitOutcome::Unverified);
        };
        if coordinator.verified_submit_target(&current) != target
            || !current
                .unresolved_writes
                .get(key)
                .is_some_and(|entry| has_delivery(entry, &digest, &target, delivered_marker))
        {
            return Ok(VerifiedSubmitOutcome::Unverified);
        }
        let enter = Step {
            kind: Kind::Key,
            payload: "enter".into(),
            submit: false,
        };
        if !matches!(
            self.dispatch(
                runtime,
                &terminal,
                enter,
                VerifiedWrite::Enter,
                guard.map(|guard| (guard, &current)),
                launch,
            )
            .await,
            Some(Ok(Delivery::Delivered))
        ) {
            return Ok(VerifiedSubmitOutcome::Unverified);
        }
        if launch {
            let delivered = coordinator
                .remember_verified_submit_delivery(
                    id,
                    key,
                    &digest,
                    &target,
                    LAUNCH_ENTER_DELIVERED,
                )
                .await?;
            return Ok(if delivered {
                VerifiedSubmitOutcome::Verified
            } else {
                VerifiedSubmitOutcome::Unverified
            });
        }
        if matches!(final_composer(probe, &terminal).await, ComposerState::Empty) {
            coordinator.clear(id, key).await?;
            return Ok(VerifiedSubmitOutcome::Verified);
        }
        Ok(VerifiedSubmitOutcome::Unverified)
    }
}

impl Coordinator {
    /// Settle a launch only after its authenticated hook supplied the matching digest.
    pub async fn confirm_launch_prompt_in(
        &self,
        tx: &gobby_core::postgres_pool::Transaction<'_>,
        id: Uuid,
        key: &str,
        prompt_digest: &str,
    ) -> Result<bool, Refusal> {
        let Some(mut terminal) = repository::get_for_update(tx, id).await? else {
            return Ok(false);
        };
        let target = self.verified_submit_target(&terminal);
        let Some(writes) = terminal.unresolved_writes.as_object_mut() else {
            return Ok(false);
        };
        if !writes.get(key).is_some_and(|entry| {
            has_delivery(entry, prompt_digest, &target, LAUNCH_ENTER_DELIVERED)
        }) {
            return Ok(false);
        }
        writes.remove(key);
        repository::set_unresolved_writes(tx, id, &terminal.unresolved_writes).await?;
        Ok(true)
    }

    pub(super) fn verified_submit_target(&self, terminal: &Terminal) -> String {
        fingerprint(
            &json!([
                self.leases.epoch().to_string(),
                terminal.attempt_generation,
                terminal.state.as_str(),
                terminal.machine_id,
                terminal.host_epoch,
                terminal.locator_key,
            ])
            .to_string(),
        )
    }

    async fn remember_verified_submit_delivery(
        &self,
        id: Uuid,
        key: &str,
        digest: &str,
        target: &str,
        delivered_marker: &str,
    ) -> Result<bool, Refusal> {
        // Mark the existing latch only after the text acknowledgement. A crash
        // or ambiguous write before this point leaves the key non-resumable.
        self.pool
            .transaction(None, async |tx| {
                let Some(mut current) = repository::get_for_update(tx, id).await? else {
                    return Ok(false);
                };
                if self.verified_submit_target(&current) != target {
                    return Ok(false);
                }
                let Some(entry) = current
                    .unresolved_writes
                    .get_mut(key)
                    .and_then(Value::as_object_mut)
                else {
                    return Ok(false);
                };
                if entry.get("payload_fingerprint").and_then(Value::as_str) != Some(digest) {
                    return Ok(false);
                }
                entry.insert(delivered_marker.into(), target.into());
                if ascii_json_len(&current.unresolved_writes.to_string())
                    > UNRESOLVED_MAX_SERIALIZED_BYTES
                {
                    return Ok(false);
                }
                repository::set_unresolved_writes(tx, id, &current.unresolved_writes).await?;
                Ok(true)
            })
            .await
    }
}

impl VerifiedSubmitLease<'_> {
    /// Use the same write latch and coordinator serialization as an ordinary write,
    /// keeping the caller's bound dispatch guard through the actual delivery.
    pub async fn write_guarded(
        &self,
        request: WriteRequest,
        guard: &dyn VerifiedWriteGuard,
    ) -> Result<Outcome, Refusal> {
        if self.action_hold.is_some() || request.terminal_id != self.terminal_id {
            return Err(Refusal::RetiredToken);
        }
        let coordinator = self.coordinator.get();
        match coordinator.admit(&self.lock, request, None).await? {
            ControlFlow::Continue(admitted) => {
                coordinator
                    .deliver(&self.lock, admitted, DeliveryMode::Guarded(guard))
                    .await
            }
            ControlFlow::Break(outcome) => Ok(outcome),
        }
    }

    /// Store the latch of one write to this terminal under the held lock, only while its row
    /// is `same`. Nothing is typed until [`Self::deliver`].
    pub async fn admit(
        &self,
        request: WriteRequest,
        same: RowCheck<'_>,
    ) -> Result<ControlFlow<Outcome, AdmittedWrite>, Refusal> {
        let request = WriteRequest {
            terminal_id: self.terminal_id,
            ..request
        };
        self.coordinator
            .get()
            .admit(&self.lock, request, Some(same))
            .await
    }

    /// Type an admitted write under the same lock.
    pub async fn deliver(
        &self,
        admitted: AdmittedWrite,
        prompt: Option<&PromptIdentity>,
    ) -> Result<Outcome, Refusal> {
        let mode = prompt.map_or(DeliveryMode::Ordinary, DeliveryMode::Prompt);
        self.coordinator
            .get()
            .deliver(&self.lock, admitted, mode)
            .await
    }

    /// Read a bounded fresh composer observation under the existing lease.
    pub async fn probe(&self, probe: &dyn ComposerProbe) -> Result<ComposerState, Refusal> {
        let terminal = self.coordinator.get().require(self.terminal_id).await?;
        refuse_pending_launch(&terminal, Origin::Daemon)?;
        Ok(read_composer(probe, &terminal).await)
    }

    /// Observe the post-key composer through the full redraw window.
    pub async fn settled_composer(
        &self,
        probe: &dyn ComposerProbe,
    ) -> Result<ComposerState, Refusal> {
        let terminal = self.coordinator.get().require(self.terminal_id).await?;
        Ok(final_composer(probe, &terminal).await)
    }

    /// Send one guarded Enter or a bounded drain on this lease. Hold an
    /// unresolved latch when delivery may have partially completed.
    pub async fn composer_key(
        &self,
        request: &VerifiedSubmitRequest,
        key: ComposerKey,
        probe: &dyn ComposerProbe,
        guard: &dyn VerifiedWriteGuard,
    ) -> Result<Option<Delivery>, Refusal> {
        if request.terminal_id != self.terminal_id {
            return Err(Refusal::IdempotencyConflict);
        }
        let (mut write, kind, payload) = match key {
            ComposerKey::Enter => (VerifiedWrite::Enter, Kind::Key, "enter".into()),
            ComposerKey::EraseLeft(count) if (1..=MAX_DRAIN_CHARACTERS).contains(&count) => {
                (VerifiedWrite::Drain, Kind::Input, "\x7f".repeat(count))
            }
            ComposerKey::EraseLeft(_) => return Ok(None),
            ComposerKey::KillLeft => (VerifiedWrite::Drain, Kind::Key, "ctrl_u".into()),
            ComposerKey::KillRight => (VerifiedWrite::Drain, Kind::Key, "ctrl_k".into()),
            ComposerKey::Backspace => (VerifiedWrite::Drain, Kind::Key, "backspace".into()),
            ComposerKey::Delete => (VerifiedWrite::Drain, Kind::Key, "delete".into()),
        };
        let coordinator = self.coordinator.get();
        let id = self.terminal_id;
        let terminal = coordinator.require(id).await?;
        refuse_pending_launch(&terminal, Origin::Daemon)?;
        let action = composer_key_action(&request.action_key);
        let target = coordinator.verified_submit_target(&terminal);
        let key_digest = fingerprint(
            &json!([
                "verified-composer-key",
                &target,
                request.idempotency_key,
                request.text,
                &payload
            ])
            .to_string(),
        );
        let resuming = if let Some(entry) = terminal.unresolved_writes.get(&action) {
            if !matches!(write, VerifiedWrite::Enter)
                || entry.get("payload_fingerprint").and_then(Value::as_str)
                    != Some(key_digest.as_str())
            {
                return Ok(None);
            }
            write = VerifiedWrite::ResumeEnter;
            true
        } else {
            false
        };
        let pending_text = if let Some(entry) = terminal.unresolved_writes.get(&request.action_key)
        {
            let digest = fingerprint(
                &json!(["verified-submit", request.idempotency_key, request.text]).to_string(),
            );
            if !allows_enter(entry, &digest, &target) {
                return Ok(None);
            }
            true
        } else {
            false
        };
        let runtime = coordinator.runtime_for(&terminal)?;
        if !resuming {
            coordinator
                .persist(id, &action, Origin::Daemon, Some(&key_digest), None, None)
                .await?;
        }
        let step = Step {
            kind,
            payload,
            submit: false,
        };
        match self
            .dispatch(
                runtime,
                &terminal,
                step,
                write,
                Some((guard, &terminal)),
                false,
            )
            .await
        {
            None => {
                if !resuming {
                    coordinator.clear(id, &action).await?;
                }
                Ok(None)
            }
            Some(Ok(Delivery::Delivered)) => {
                coordinator.clear(id, &action).await?;
                if pending_text
                    && matches!(final_composer(probe, &terminal).await, ComposerState::Empty)
                {
                    coordinator.clear(id, &request.action_key).await?;
                }
                Ok(Some(Delivery::Delivered))
            }
            Some(Ok(uncertain)) => Ok(Some(uncertain)),
            Some(Err(failure)) => {
                if !resuming && failure.stage == Stage::None {
                    coordinator.clear(id, &action).await?;
                }
                Err(Refusal::Write(failure))
            }
        }
    }

    /// Erase a composer under an initial continuation's verified write lease.
    /// Keep the recovery record when the delivery of any erase key is uncertain.
    pub async fn wipe_composer(
        &self,
        request: &VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
        guard: &dyn VerifiedWriteGuard,
        proof_window: Duration,
        proof_poll: Duration,
    ) -> Result<bool, Refusal> {
        if request.terminal_id != self.terminal_id {
            return Err(Refusal::IdempotencyConflict);
        }
        let coordinator = self.coordinator.get();
        let id = self.terminal_id;
        let terminal = coordinator.require(id).await?;
        let action = composer_key_action(&request.action_key);
        if terminal.unresolved_writes.get(&action).is_some() {
            return Ok(false);
        }
        let target = coordinator.verified_submit_target(&terminal);
        let pending_text = terminal.unresolved_writes.get(&request.action_key);
        if let Some(entry) = pending_text {
            let digest = fingerprint(
                &json!(["verified-submit", request.idempotency_key, request.text]).to_string(),
            );
            if !allows_enter(entry, &digest, &target) {
                return Ok(false);
            }
        }
        if !guard.allows(&terminal, VerifiedWrite::Drain).await
            || !wait_for_composer(probe, &terminal, proof_window, proof_poll, |state| {
                !matches!(state, ComposerState::Unreadable)
            })
            .await
        {
            return Ok(false);
        }
        let runtime = coordinator.runtime_for(&terminal)?;
        let digest = fingerprint(
            &json!([
                "verified-composer-wipe",
                target,
                request.idempotency_key,
                request.text
            ])
            .to_string(),
        );
        coordinator
            .persist(id, &action, Origin::Daemon, Some(&digest), None)
            .await?;

        // Keep the compact wipe's bound of 128 pairs in each direction. A
        // redraw may be unreadable, so only a readable empty frame ends rounds.
        const ROUNDS: usize = 16;
        for round in 0..ROUNDS {
            let keys = (round == 0)
                .then_some("insert")
                .into_iter()
                .chain((0..8).flat_map(|_| ["delete", "ctrl_k"]))
                .chain((0..8).flat_map(|_| ["backspace", "ctrl_u"]));
            for key in keys {
                let step = Step {
                    kind: Kind::Key,
                    payload: key.into(),
                    submit: false,
                };
                let result = self
                    .dispatch(
                        runtime,
                        &terminal,
                        step,
                        VerifiedWrite::Drain,
                        Some((guard, &terminal)),
                    )
                    .await;
                match result {
                    Some(Ok(Delivery::Delivered)) => {}
                    None => {
                        coordinator.clear(id, &action).await?;
                        return Ok(false);
                    }
                    Some(Err(failure)) => {
                        if failure.stage == Stage::None {
                            coordinator.clear(id, &action).await?;
                        }
                        return Err(Refusal::Write(failure));
                    }
                    Some(Ok(_)) => return Ok(false),
                }
            }
            if round + 1 < ROUNDS
                && matches!(read_composer(probe, &terminal).await, ComposerState::Empty)
            {
                break;
            }
        }

        if !wait_for_composer(probe, &terminal, proof_window, proof_poll, |state| {
            matches!(state, ComposerState::Empty)
        })
        .await
            || !guard.allows(&terminal, VerifiedWrite::Drain).await
        {
            coordinator.clear(id, &action).await?;
            return Ok(false);
        }
        if pending_text.is_some() {
            coordinator.clear(id, &request.action_key).await?;
        }
        coordinator.clear(id, &action).await?;
        Ok(true)
    }
}

async fn wait_for_composer(
    probe: &dyn ComposerProbe,
    terminal: &Terminal,
    window: Duration,
    poll: Duration,
    accepts: impl Fn(ComposerState) -> bool,
) -> bool {
    let deadline = Instant::now() + window;
    while Instant::now() < deadline {
        if let Ok(state) = timeout_at(deadline, probe.read(terminal)).await
            && accepts(state)
        {
            return true;
        }
        sleep_until(deadline.min(Instant::now() + poll)).await;
    }
    false
}

fn composer_key_action(action: &str) -> String {
    format!("{action}:composer-key")
}

fn allows_enter(entry: &Value, digest: &str, target: &str) -> bool {
    has_delivery(entry, digest, target, TEXT_DELIVERED)
}

fn has_delivery(entry: &Value, digest: &str, target: &str, delivered_marker: &str) -> bool {
    entry.get("payload_fingerprint").and_then(Value::as_str) == Some(digest)
        && entry.get(delivered_marker).and_then(Value::as_str) == Some(target)
}

async fn read_composer(probe: &dyn ComposerProbe, terminal: &Terminal) -> ComposerState {
    timeout(PROBE_TIMEOUT, probe.read(terminal))
        .await
        .unwrap_or(ComposerState::Unreadable)
}

async fn final_composer(probe: &dyn ComposerProbe, terminal: &Terminal) -> ComposerState {
    let deadline = Instant::now() + VERIFY_WINDOW;
    loop {
        let at_deadline = Instant::now() >= deadline;
        let frame = read_composer(probe, terminal).await;
        if at_deadline {
            return frame;
        }
        // The pre-write empty frame can survive the first post-Enter read.
        sleep_until((Instant::now() + VERIFY_POLL).min(deadline)).await;
    }
}
