//! The transcript processor: registration, polling, flushes and turn completion.
//!
//! Dormant: nothing constructs one yet. Failures a pass cannot report through its result
//! stay silent here, because daemon event-loop paths add no logging. Usage and quota
//! effects live in `processor_usage`; the transcript mirror, speech and broadcast
//! effects in `processor_effects`, which logs only Python's five warnings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::processor_effects::{self, Published};
use crate::processor_transcripts::{
    Completion, PassOutcome, Progress, Registration, TurnLock, blocking, run_pass, save_completion,
};
use crate::processor_usage::store_counts;
use crate::transcript_mirror::TranscriptMirror;
use crate::transcript_processing::ModelWindows;
use crate::transcript_service::MISSING_TRANSCRIPT_PATH;
use crate::transcripts::message_stats::MessageStats;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const COMPLETE_TURN_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_TIME: Duration = Duration::from_millis(250);
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Where the processor keeps its indexes below the cache directory. The HTTP readers index
/// the same transcripts directly in the cache directory, possibly past the records this
/// processor has handled, so it never resumes from theirs.
const INDEX_SUBDIRECTORY: &str = "processor";

const STOPPED: &str = "processor is stopped";
const NOT_REGISTERED: &str = "session is not registered";

/// A completed flush attempt, including ordinary processor refusals.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SessionFlushResult {
    pub flushed: bool,
    pub error: Option<String>,
}

impl SessionFlushResult {
    fn flushed() -> Self {
        Self {
            flushed: true,
            error: None,
        }
    }

    fn refused(error: impl Into<String>) -> Self {
        Self {
            flushed: false,
            error: Some(error.into()),
        }
    }
}

/// Session row fields required before opening a transcript.
pub struct ProcessorSession {
    pub machine_id: Uuid,
    pub source: String,
    pub transcript_path: Option<PathBuf>,
}

/// A session's registration and durable tail progress.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcessorState {
    pub transcript_path: PathBuf,
    pub source: String,
    pub mirror_start_offset: u64,
    pub byte_offset: Option<u64>,
    pub message_index: Option<u64>,
    pub current_group: Option<String>,
    pub restored_render: bool,
    pub pending_turn_completion: bool,
    /// The running counts over every record read so far.
    pub stats: Option<MessageStats>,
    /// The last pass that moved the offset ended at the end of the transcript.
    pub caught_up: bool,
}

/// What a processing pass reports to its owner.
#[derive(Debug, PartialEq, Eq)]
pub enum ProcessorEvent {
    Revive(Uuid),
    Touch(Uuid),
    EndInterruptedTurn {
        session_id: Uuid,
        source: String,
        cursor: u64,
    },
    /// A `token_event` or `session_usage_updated` frame whose rows are committed.
    Usage(Value),
    /// A committed write changed the session's reasoning effort or model.
    SessionUpdated(Uuid),
    /// A committed write changed the session's last assistant text or cleared its status
    /// line.
    ActivityLineChanged(Uuid),
    /// One rendered message for the attached session's speech feed, after its mirror.
    /// `complete` is false for the open group. A failed feed never stops the
    /// `SessionMessage` that follows it.
    Speech {
        session_id: Uuid,
        message: Value,
        complete: bool,
    },
    /// The `session_message` broadcast of one rendered message, after its `Speech`.
    SessionMessage {
        session_id: Uuid,
        message: Value,
        complete: bool,
    },
}

/// Where a pass stores the stats and usage it reads.
pub struct LiveLedger<'a> {
    pub pool: &'a Pool,
    pub windows: &'a dyn ModelWindows,
}

/// One fresh transcript record that may carry a provider's quota reading.
#[derive(Debug, PartialEq, Eq)]
pub struct QuotaSignal {
    pub record: Map<String, Value>,
    pub observed_at: DateTime<Utc>,
    /// The record's byte offset in the transcript.
    pub cursor: u64,
}

/// The owner's lookups, effects and clocks for the dormant processor.
pub trait ProcessorHost: Send + Sync {
    /// Without a ledger a pass stores no stats or usage.
    fn ledger(&self) -> Option<LiveLedger<'_>>;
    fn wall_clock(&self) -> DateTime<Utc>;
    /// Whether the record holds a reading of this provider's quota.
    fn reads_quota(&self, provider: &str, signal: &QuotaSignal) -> bool;
    /// The session's current turn generation.
    fn turn_generation(&self, id: Uuid) -> BoxFut<'_, Result<i64, DomainError>>;
    /// Takes the quota readings of one pass, in transcript order. The owner keeps the
    /// newest one per component. `source_key` is `session:generation`.
    fn observe_quota<'a>(
        &'a self,
        provider: &'a str,
        source_key: String,
        signals: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>>;
    fn local_machine(&self) -> Uuid;
    /// The folders a transcript may be read from.
    fn transcript_roots(&self) -> Vec<PathBuf>;
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>>;
    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>>;
    /// The transcript mirror's owner. None is Python's processor without a communications
    /// manager: no mirror, retry, floor or delivery lookup, while speech and broadcast run.
    fn transcript_mirror(&self) -> Option<&dyn TranscriptMirror> {
        None
    }
    fn now(&self) -> Duration;
    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()>;
}

/// A dormant processor instance. Dropping it ends the poll loop.
pub struct Processor {
    inner: Arc<Inner>,
}

struct Inner {
    host: Arc<dyn ProcessorHost>,
    cache_dir: PathBuf,
    state: Mutex<State>,
    /// Read for every pass and turn completion, so a stop can wait for the running ones.
    active: RwLock<()>,
}

#[derive(Default)]
struct State {
    stopped: bool,
    poll: Option<JoinHandle<()>>,
    registrations: HashMap<Uuid, Arc<Registration>>,
    last_ticket: u64,
    /// The newest registration call that took effect for each session, or the newest
    /// unregistration. An older call still in flight changes nothing.
    settled: HashMap<Uuid, u64>,
    /// Each session's turn lock, kept while any registration of the session holds it.
    turns: HashMap<Uuid, TurnLock>,
}

impl State {
    fn is_running(&self) -> bool {
        self.poll.as_ref().is_some_and(|poll| !poll.is_finished())
    }

    fn is_current(&self, registration: &Arc<Registration>) -> bool {
        self.registrations
            .get(&registration.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, registration))
    }

    /// Whether a registration of this path stays as it is. The call still counts, so an
    /// older one for another path cannot replace it.
    fn keeps_existing(&mut self, session_id: Uuid, path: &Path, ticket: u64) -> bool {
        let same_path = self
            .registrations
            .get(&session_id)
            .is_some_and(|current| current.path == path);
        if same_path {
            self.settle(session_id, ticket);
        }
        same_path
    }

    /// The session's turn lock, shared with every other registration of it that is
    /// still held anywhere. Locks that nothing else holds are dropped here.
    fn turn(&mut self, session_id: Uuid) -> TurnLock {
        self.turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        self.turns.entry(session_id).or_default().clone()
    }

    fn ticket(&mut self) -> u64 {
        self.last_ticket += 1;
        self.last_ticket
    }

    fn settle(&mut self, session_id: Uuid, ticket: u64) -> bool {
        let settled = self.settled.entry(session_id).or_default();
        let newest = ticket > *settled;
        if newest {
            *settled = ticket;
        }
        newest
    }

    fn unregister(&mut self, session_id: Uuid) {
        let ticket = self.ticket();
        self.settle(session_id, ticket);
        self.registrations.remove(&session_id);
    }
}

impl Processor {
    pub fn new(host: Arc<dyn ProcessorHost>, cache_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                host,
                cache_dir: cache_dir.join(INDEX_SUBDIRECTORY),
                state: Mutex::default(),
                active: RwLock::default(),
            }),
        }
    }

    /// Starts the poll loop. A running processor keeps the one it has.
    pub async fn start(&self) {
        let mut state = self.inner.state();
        if state.is_running() {
            return;
        }
        state.stopped = false;
        state.poll = Some(tokio::spawn(poll(self.inner.clone())));
    }

    /// Closes admission, drains active passes and joins the poll loop.
    pub async fn stop(&self) {
        self.inner.state().stopped = true;
        // Close admission first. A poll already inside a pass must finish publishing
        // before cancellation can interrupt its idle sleep or the next pass.
        let _drained = self.inner.active.write().await;
        let poll = self.inner.state().poll.take();
        if let Some(poll) = poll {
            poll.abort();
            let _ = poll.await;
        }
        for registration in self.inner.registrations() {
            registration.progress().completion = None;
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.state().is_running()
    }

    pub fn state(&self, session_id: Uuid) -> Option<ProcessorState> {
        let registration = self.inner.registration(session_id)?;
        let progress = registration.progress();
        Some(ProcessorState {
            transcript_path: registration.path.clone(),
            source: registration.source.clone(),
            mirror_start_offset: progress.mirror_start_offset,
            byte_offset: progress.offset,
            message_index: progress.message_index.map(|index| index as u64),
            current_group: progress.render.current().map(|message| message.id.clone()),
            restored_render: progress.restored_render,
            pending_turn_completion: progress.completion.is_some(),
            stats: progress.stats.clone(),
            caught_up: progress.caught_up,
        })
    }

    /// Registers a transcript this machine owns. The file may not exist yet. When calls
    /// for one session overlap, the latest call wins and an older one returns Ok without
    /// effect. A session that is missing or belongs to another machine is refused, and
    /// its existing registration ends.
    pub async fn register(
        &self,
        session_id: Uuid,
        transcript_path: &Path,
        source: &str,
    ) -> Result<(), DomainError> {
        self.inner
            .register(session_id, transcript_path, source)
            .await
            .map(drop)
    }

    pub fn unregister(&self, session_id: Uuid) {
        self.inner.state().unregister(session_id);
    }

    /// Capture the registration present before an external conditional update.
    pub fn registration_snapshot(&self, session_id: Uuid) -> Option<RegistrationSnapshot> {
        self.inner
            .registration(session_id)
            .map(RegistrationSnapshot)
    }

    /// Retire the observed registration without cancelling a pending replacement.
    pub fn unregister_if_current(&self, snapshot: &RegistrationSnapshot) -> bool {
        let mut state = self.inner.state();
        if !state.is_current(&snapshot.0) {
            return false;
        }
        state.registrations.remove(&snapshot.0.session_id);
        true
    }

    /// Runs one bounded pass. False means a catch-up has bytes left.
    pub async fn process(&self, session_id: Uuid, at_eof: bool) -> Result<bool, DomainError> {
        match self.inner.registration(session_id) {
            Some(registration) => self.inner.process(&registration, at_eof).await,
            None => Ok(true),
        }
    }

    /// Passes until the whole transcript is read. A failed pass is reported in the result.
    pub async fn flush(&self, session_id: Uuid) -> Result<SessionFlushResult, DomainError> {
        if self.inner.state().stopped {
            return Ok(SessionFlushResult::refused(STOPPED));
        }
        let Some(registration) = self.inner.registration(session_id) else {
            return Ok(SessionFlushResult::refused(NOT_REGISTERED));
        };
        loop {
            let pass = self.inner.process(&registration, true).await;
            if self.inner.state().stopped {
                return Ok(SessionFlushResult::refused(STOPPED));
            }
            match pass {
                Ok(true) => return Ok(SessionFlushResult::flushed()),
                Ok(false) => {}
                Err(error) => return Ok(SessionFlushResult::refused(error.message())),
            }
        }
    }

    /// Reads through the end of a turn and closes its final assistant group once the
    /// expected text is there, or once the group stops changing when no text is expected.
    /// After a timeout the completion stays pending, and a later pass can finish it.
    pub async fn complete_turn(
        &self,
        session_id: Uuid,
        expected_final_text: Option<&str>,
    ) -> Result<SessionFlushResult, DomainError> {
        let inner = &self.inner;
        if inner.state().stopped {
            return Ok(SessionFlushResult::refused(STOPPED));
        }
        let Some(registration) = inner.registration(session_id) else {
            return Ok(SessionFlushResult::refused(NOT_REGISTERED));
        };
        let deadline = inner.host.now() + COMPLETE_TURN_TIMEOUT;
        let _active = inner.active.read().await;
        let _turn = registration.turn.lock().await;
        registration.progress().completion = None;
        let mut armed = false;
        loop {
            let mut completed = false;
            loop {
                if let Some(refusal) = inner.refusal(&registration) {
                    return Ok(SessionFlushResult::refused(refusal));
                }
                let pass = inner.pass(&registration, true).await?;
                completed |= pass.completed_turn;
                if pass.caught_up {
                    break;
                }
            }
            if let Some(refusal) = inner.refusal(&registration) {
                return Ok(SessionFlushResult::refused(refusal));
            }
            if !armed {
                // Only records after this point can end the turn being completed.
                armed = true;
                registration.progress().completion = Some(Completion {
                    expected: expected_final_text
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned),
                    previous: None,
                    stable_since: inner.host.now(),
                });
            }
            if completed {
                return Ok(SessionFlushResult::flushed());
            }
            if let Some(published) = inner.finish_pending_turn(&registration) {
                inner.publish_completion(&registration, published).await;
                return Ok(SessionFlushResult::flushed());
            }
            if inner.host.now() >= deadline {
                return Ok(SessionFlushResult::refused(
                    "final transcript text not yet present",
                ));
            }
            inner.host.sleep(SETTLE_POLL_INTERVAL).await;
        }
    }

    /// Catches up a Codex transcript. A session that is not registered is registered for
    /// this flush only.
    pub async fn reconcile_codex_transcript(
        &self,
        session_id: Uuid,
    ) -> Result<SessionFlushResult, DomainError> {
        let inner = &self.inner;
        let registered = inner
            .registration(session_id)
            .is_some_and(|registration| registration.source == "codex");
        if registered {
            return self.flush(session_id).await;
        }
        let row = inner.host.session(session_id).await?;
        let Some(row) = row.filter(|row| row.source == "codex") else {
            return Ok(SessionFlushResult::refused(
                "session is not registered as Codex",
            ));
        };
        let Some(path) = row.transcript_path.filter(|path| {
            !path.as_os_str().is_empty() && path != Path::new(MISSING_TRANSCRIPT_PATH)
        }) else {
            return Ok(SessionFlushResult::refused(
                "Codex session transcript is unavailable",
            ));
        };
        let _temporary = inner
            .register(session_id, &path, "codex")
            .await?
            .map(|registration| TemporaryRegistration {
                inner,
                registration,
            });
        self.flush(session_id).await
    }
}

/// An opaque snapshot of an installed processor registration.
pub struct RegistrationSnapshot(Arc<Registration>);

impl Drop for Processor {
    fn drop(&mut self) {
        if let Some(poll) = self.inner.state().poll.take() {
            poll.abort();
        }
    }
}

async fn poll(inner: Arc<Inner>) {
    loop {
        for registration in inner.registrations() {
            // A failed session is read again by the next poll.
            let _ = inner.process(&registration, false).await;
        }
        inner.host.sleep(POLL_INTERVAL).await;
    }
}

/// Ends a registration that one reconcile made, also when its caller gives up.
struct TemporaryRegistration<'a> {
    inner: &'a Inner,
    registration: Arc<Registration>,
}

impl Drop for TemporaryRegistration<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        if state.is_current(&self.registration) {
            state.unregister(self.registration.session_id);
        }
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn registration(&self, session_id: Uuid) -> Option<Arc<Registration>> {
        self.state().registrations.get(&session_id).cloned()
    }

    fn registrations(&self) -> Vec<Arc<Registration>> {
        self.state().registrations.values().cloned().collect()
    }

    /// Why this registration takes no more work, if it does not.
    fn refusal(&self, registration: &Arc<Registration>) -> Option<&'static str> {
        let state = self.state();
        if state.stopped {
            Some(STOPPED)
        } else {
            (!state.is_current(registration)).then_some(NOT_REGISTERED)
        }
    }

    /// Returns the registration this call made, or none when the path was already
    /// registered or a later call took over.
    async fn register(
        &self,
        session_id: Uuid,
        path: &Path,
        source: &str,
    ) -> Result<Option<Arc<Registration>>, DomainError> {
        let ticket = self.state().ticket();
        let row = self.host.session(session_id).await?;
        // Ownership comes before any use of the path, so another machine's transcript is
        // never looked up, opened or indexed here.
        if let Err(refusal) = self.authorize(session_id, row) {
            let mut state = self.state();
            if state.settle(session_id, ticket) {
                state.registrations.remove(&session_id);
            }
            return Err(refusal);
        }
        if self.state().keeps_existing(session_id, path, ticket) {
            return Ok(None);
        }
        let turn = self.state().turn(session_id);
        let ledger = self.host.ledger();
        // The session's turn is shared by all its registrations. A pass, turn completion
        // or count write of the one this replaces finishes first, so the resume snapshot
        // below reads what it left, and no pass may store newer counts before the resumed
        // ones are written.
        let _turn = turn.lock().await;
        let (open_path, roots, cache_dir, open_source) = (
            path.to_path_buf(),
            self.host.transcript_roots(),
            self.cache_dir.clone(),
            source.to_owned(),
        );
        // Read before the file, so an attachment made in between is seen by the first pass.
        let start = match self.host.transcript_mirror() {
            Some(mirror) => {
                let session = session_id.to_string();
                Some(mirror.transcript_mirror_start_offset(&session).await)
            }
            None => None,
        };
        let now = self.host.wall_clock();
        let progress = blocking(move || {
            Progress::open(
                &open_path,
                &roots,
                &cache_dir,
                &open_source,
                session_id,
                start,
                now,
            )
        })
        .await?;
        let resumed = progress.stats.clone();
        let registration = Arc::new(Registration::new(
            session_id,
            path.to_path_buf(),
            source.to_owned(),
            turn.clone(),
            progress,
        ));
        {
            let mut state = self.state();
            if state.keeps_existing(session_id, path, ticket) || !state.settle(session_id, ticket) {
                return Ok(None);
            }
            state.registrations.insert(session_id, registration.clone());
        }
        if let (Some(ledger), Some(stats)) = (ledger, resumed) {
            match store_counts(ledger.pool, session_id, &stats).await {
                Ok(true) => {
                    let event = ProcessorEvent::ActivityLineChanged(session_id);
                    let _ = self.host.observe(event).await;
                }
                Ok(false) => {}
                Err(error) => {
                    let mut state = self.state();
                    if state.is_current(&registration) {
                        state.registrations.remove(&session_id);
                    }
                    return Err(error);
                }
            }
        }
        Ok(Some(registration.clone()))
    }

    fn authorize(
        &self,
        session_id: Uuid,
        row: Option<ProcessorSession>,
    ) -> Result<(), DomainError> {
        let Some(row) = row else {
            return Err(DomainError::new(
                DomainErrorClass::Missing,
                format!("Session {session_id} not found"),
            ));
        };
        let local = self.host.local_machine();
        if !local.is_nil() && local == row.machine_id {
            return Ok(());
        }
        let local = if local.is_nil() {
            "unavailable".to_owned()
        } else {
            local.to_string()
        };
        Err(DomainError::new(
            DomainErrorClass::Forbidden,
            format!(
                "Session {session_id} belongs to remote machine {}; local machine is {local}",
                row.machine_id
            ),
        ))
    }

    async fn process(
        &self,
        registration: &Arc<Registration>,
        at_eof: bool,
    ) -> Result<bool, DomainError> {
        let _active = self.active.read().await;
        let _turn = registration.turn.lock().await;
        if self.refusal(registration).is_some() {
            return Ok(true);
        }
        let pending = registration.progress().completion.is_some();
        let pass = self.pass(registration, at_eof || pending).await?;
        if pass.caught_up
            && pending
            && let Some(published) = self.finish_pending_turn(registration)
        {
            self.publish_completion(registration, published).await;
        }
        Ok(pass.caught_up)
    }

    /// Publishes the group a turn completion closed. The publication stands when the save
    /// after it fails; the next pass saves again.
    async fn publish_completion(&self, registration: &Registration, published: Published) {
        let host = self.host.as_ref();
        processor_effects::publish(host, registration, published).await;
        let _ = save_completion(host, &self.cache_dir, registration).await;
    }

    async fn pass(
        &self,
        registration: &Arc<Registration>,
        at_eof: bool,
    ) -> Result<PassOutcome, DomainError> {
        run_pass(self.host.as_ref(), &self.cache_dir, registration, at_eof).await
    }

    /// Closes the open group when it satisfies the pending completion. The caller holds
    /// the registration's turn and has read to the end of the transcript. `None` while
    /// the completion waits; otherwise the group it closed, if any, to publish whole.
    fn finish_pending_turn(&self, registration: &Registration) -> Option<Published> {
        let now = self.host.now();
        let mut guard = registration.progress();
        let progress = &mut *guard;
        let Some(completion) = &mut progress.completion else {
            return None;
        };
        let message = progress.render.current();
        let current = message.map(|message| (message.id.clone(), message.content.clone()));
        if current != completion.previous {
            completion.previous = current;
            completion.stable_since = now;
        }
        let settled = now.saturating_sub(completion.stable_since) >= SETTLE_TIME;
        let assistant = message.filter(|message| message.role == "assistant");
        let ready = match (assistant, &completion.expected) {
            (Some(message), Some(expected)) => {
                message.content.trim_end().ends_with(expected.trim_end())
            }
            (None, Some(_)) => false,
            (_, None) => settled,
        };
        if !ready {
            return None;
        }
        let mut published = Published::default();
        if assistant.is_some()
            && let Some((_, closed)) = progress.render.close_current()
        {
            // A confirmed turn mirrors whole (sessions/processor_lifecycle.py:247).
            if self.host.transcript_mirror().is_some() {
                processor_effects::confirm_turn(&mut progress.mirror_eligibility, &closed);
            }
            published.closed.push(closed);
        }
        progress.completion = None;
        Some(published)
    }
}
