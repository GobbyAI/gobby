//! The worker turn composer: each turn transition through the native reducer, and the composer
//! ledger's half through the Python worker's composer ops (event_handlers/_base.py:118-261).
//!
//! Observer mode routes ledger effects to Python. A reducer
//! failure is logged and swallowed and the composer half still runs, as Python does. A failed op,
//! a refused op and a missing worker each log one warning, which names the op, the session and a
//! fixed class and never the worker's text, and succeed: the hook never fails on the composer. A
//! close refused because no dialog is open is the usual case and logs nothing, as in Python.
//!
//! Every op carries only the admitted binding's five facts and its one declared extra, and makes
//! no database call here; the worker resolves the terminal itself. Differences from Python:
//! - `submitted` and `clear_submit` send the same `composer.record_submit`, as Python's A2 and
//!   SM9 both call `_record_composer_submit`. On a native seat that op waits up to about 1 s
//!   for the Enter to reach the ledger. Python never waits there under a row lock, but a caller
//!   that holds `FOR UPDATE` on the session and terminal rows across `clear_submit` blocks
//!   their other writers for up to that long.
//! - Python's host event reader is serial. A terminal exit queued ahead of the Enter writes
//!   that terminal's row. So does the first keystroke after an automatic-write quarantine
//!   (write_coordinator.py:722). Under such a caller's lock, the Enter is then observed only
//!   after the wait ends, and the ledger can keep the consumed input as a draft.
//! - Python checks for an open wait in memory before each resume's close. Here a resume skips
//!   the close once the current worker has answered one with no open since. The ledger keeps
//!   open waits on disk, so a new worker is asked again.
//! - Python's call cannot be refused by a busy link. An op that was never written is tried again
//!   within its deadline, except a close, which the next tool event sends again.
//! - COORD-26902-N1: a provider-limit hold still unwritten at its deadline is dropped, and one
//!   warning names its seat. It also waits for a worker when none is attached. While a worker is
//!   stopping it is still attached and refuses the hold, which is then dropped at once with an
//!   op's usual warning. The next provider limit sets the hold again.
//! - Python's hooks and ledger share one process. Here a submit can arrive while no worker serves,
//!   as during a restart. Its record then waits outside the hook for at most
//!   `hooks.composer_submit_wait_seconds` and carries the time of the submit, so the ledger
//!   settles nothing typed after it. At the limit it is dropped with one warning. A submit that
//!   fails in any other way is not kept.
//! - The worker's link carries one frame at a time. Once an op has used up its limit behind a
//!   frame, a resume's close, a queued submit and an open are skipped while that same frame is in
//!   flight, so a hung worker costs tool calls one limit. A prompt's submit, a provider-limit hold
//!   and the closes nothing repeats are always tried.
//! - After a close that failed or got no answer, the seat's next close says "ambiguous", which
//!   keeps text typed into the wait that stayed open. Python says "resumed" again and drops it. A
//!   resume's close that is answered late still lands as "resumed" and drops what was typed before
//!   it landed. A daemon restart forgets which seats owe an "ambiguous" close.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::end_turn::end_turn;
use gobby_agents::turn::{
    QueuedPromptObservation, ResumedTool, TurnEvidence, TurnTransition, begin_turn, current_turn,
    enter_wait, resolve_wait, resumed_work, resumed_work_with_queued_prompt,
};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_sessions::transcript_service::HubTranscriptsSource;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use self::waiting::Waiting;

use super::super::TurnComposer;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{
    ComposerOp, MIN_WRITE_BUDGET, OpError, WorkerOpClient, WorkerOps,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use native::LinkedLedger;
pub(super) use native::NativeLedger;

mod native;
mod waiting;

/// How long one composer op may take; it covers the ledger's 1 s input wait.
const OP_DEADLINE: Duration = Duration::from_secs(5);
/// How long an op that was never written waits before it is tried again.
const RETRY_EVERY: Duration = Duration::from_millis(50);
/// The warning's class of an op that found no attached worker.
const NO_WORKER: &str = "no_worker";

/// How long a submit may wait for a worker, read when the submit arrives.
pub(super) type SubmitWait = Arc<dyn Fn() -> Duration + Send + Sync>;

/// One seat's newest resume close, kept only while no open has followed it.
#[derive(PartialEq, Eq)]
enum SeatClose {
    /// Sent under this token and not yet answered.
    Sent(u64),
    /// Answered by this worker generation, so the seat has no open wait.
    Answered(u64),
}

/// The resume closes that let a later resume skip its own, and the closes still owed.
#[derive(Default)]
struct Closes {
    tokens: u64,
    seats: HashMap<Uuid, SeatClose>,
    /// Seats whose last close failed or got no answer, so their wait may still be open. Only an
    /// answered close or submit settles one; an open, a turn's end and a new worker do not.
    owed: HashSet<Uuid>,
}

/// How one op is tried.
#[derive(Clone, Copy)]
struct Attempt {
    deadline: Instant,
    /// Not sent while the link is still held by the frame an earlier op ran out of time behind.
    skips: bool,
    /// Tried again when it was never written.
    retries: bool,
}

impl Attempt {
    /// For an op nothing repeats: always sent, and tried again until its deadline.
    fn new() -> Self {
        Self {
            deadline: Instant::now() + OP_DEADLINE,
            skips: false,
            retries: true,
        }
    }

    /// For an op whose loss only holds automatic writes back.
    fn skipping(self) -> Self {
        Self {
            skips: true,
            ..self
        }
    }

    /// For a close, which the next tool event sends again.
    fn once(self) -> Self {
        Self {
            retries: false,
            ..self
        }
    }

    /// Whether too little time is left for another frame to be written.
    fn is_spent(self) -> bool {
        self.deadline.saturating_duration_since(Instant::now()) < MIN_WRITE_BUDGET
    }
}

impl Closes {
    fn send(&mut self, seat: Uuid) -> u64 {
        self.tokens += 1;
        self.seats.insert(seat, SeatClose::Sent(self.tokens));
        self.tokens
    }

    /// Settles the close sent under `token`, unless an open or a newer close replaced it.
    fn settle(&mut self, seat: Uuid, token: u64, answered_by: Option<u64>) {
        if self.seats.get(&seat) != Some(&SeatClose::Sent(token)) {
            return;
        }
        self.seats.remove(&seat);
        if let Some(generation) = answered_by {
            // An older worker's answers can never be used again.
            self.seats.retain(
                |_, close| !matches!(close, SeatClose::Answered(other) if *other != generation),
            );
            self.seats.insert(seat, SeatClose::Answered(generation));
        }
    }
}

/// Forgets a seat's close when an open begins and again when it ends. A close can be answered
/// after the open began, or be sent and answered while the open waits for room on the link.
struct Opening<'a> {
    closes: &'a Mutex<Closes>,
    seat: Uuid,
}

impl<'a> Opening<'a> {
    fn begin(closes: &'a Mutex<Closes>, seat: Uuid) -> Self {
        lock(closes).seats.remove(&seat);
        Self { closes, seat }
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        lock(self.closes).seats.remove(&self.seat);
    }
}

/// Leaves a seat owing a close when one ends, also when its hook is dropped first. The caller
/// settles it once the close was answered.
struct Closing<'a> {
    closes: &'a Mutex<Closes>,
    seat: Uuid,
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        lock(self.closes).owed.insert(self.seat);
    }
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The one warning of an op that was not applied.
fn op_failed(op: ComposerOp, session: Uuid, kind: &str) {
    tracing::warn!(op = op.name(), %session, kind, "Turn composer op failed");
}

/// The pool and the worker's op client, shared with the submits that wait for a worker.
struct Sender<C> {
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    /// The worker generation and frame that held the link when an op last ran out of time.
    hung: Mutex<Option<(u64, u64)>>,
}

impl<C: WorkerChannel + Send + Sync + 'static> Sender<C> {
    /// Sends `op` with the binding's five facts and `extra` under the lease of `ops`, and returns
    /// the generation of the worker that answered it true or false. Anything but a true reply logs
    /// one warning with the op, the session and the failure's fixed class, and succeeds, except a
    /// false `composer.close_wait`: no dialog was open.
    ///
    /// Only an op that was never written is tried again, all before the attempt's deadline.
    async fn send(
        &self,
        ops: &WorkerOps<C>,
        binding: WakeBinding<'_>,
        op: ComposerOp,
        extra: Option<(&str, Value)>,
        attempt: Attempt,
    ) -> Option<u64> {
        let mut params = json!({
            "session_id": binding.session.to_string(),
            "machine_id": binding.scope.machine_id.to_string(),
            "project_id": binding.scope.project_id.to_string(),
            "source": binding.source,
            "external_id": binding.external_id,
        });
        if let Some((key, value)) = extra {
            params[key] = value;
        }
        let (reply, client) = loop {
            let client = ops.current();
            let reply = match &client {
                Some(client) if attempt.skips && self.is_hung(client) => {
                    break (Err((OpError::Unwritten, "link_hung")), None);
                }
                Some(client) => {
                    client
                        .invoke_composer(op, params.clone(), attempt.deadline)
                        .await
                }
                // Only a provider-limit hold waits for a worker (COORD-26902-N1), and only
                // while its lease holds.
                None if op == ComposerOp::Block && !ops.lease_lost() => {
                    Err((OpError::Unwritten, NO_WORKER))
                }
                None => Err((OpError::NotServing, NO_WORKER)),
            };
            let again = matches!(reply, Err((OpError::Unwritten, _)))
                && attempt.retries
                && Instant::now() + RETRY_EVERY < attempt.deadline;
            if !again {
                break (reply, client);
            }
            tokio::time::sleep(RETRY_EVERY).await;
        };
        // A full queue refuses an op at once; that says nothing about the frame on the link.
        if matches!(reply, Err((OpError::Deadline | OpError::Unwritten, _)))
            && attempt.is_spent()
            && let Some(client) = &client
            && let Some(frame) = client.frame_in_flight()
        {
            *lock(&self.hung) = Some((client.generation(), frame));
        }
        let generation = client.map(|client| client.generation());
        let kind = match reply {
            Ok(Value::Bool(true)) => return generation,
            Ok(Value::Bool(false)) if op == ComposerOp::CloseWait => return generation,
            Err((OpError::Unwritten, _)) if op == ComposerOp::Block => {
                tracing::warn!(
                    session = %binding.session,
                    kind = "provider_limit",
                    "Provider limit hold was never sent"
                );
                return None;
            }
            Ok(Value::Bool(false)) => "answered_false",
            Ok(_) => "answered_other",
            // The class only: a worker's own message may quote what it was given.
            Err((_, class)) => class,
        };
        op_failed(op, binding.session, kind);
        None
    }

    /// Whether the frame an earlier op ran out of time behind is still on `client`'s link.
    fn is_hung(&self, client: &WorkerOpClient<C>) -> bool {
        let frame = client.frame_in_flight();
        frame.is_some_and(|frame| *lock(&self.hung) == Some((client.generation(), frame)))
    }
}

/// The turn composer over the serve pool, the worker's op client and the session status sink.
pub(super) struct WorkerTurnComposer<C> {
    pool: Arc<Pool>,
    sender: Arc<Sender<C>>,
    status: StatusSink,
    transcripts: HubTranscriptsSource,
    closes: Mutex<Closes>,
    wait: SubmitWait,
    waiting: Arc<Mutex<Waiting>>,
    native: Option<NativeLedger>,
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTurnComposer<C> {
    /// A composer whose submits do not wait for a worker.
    pub(super) fn new(
        pool: Arc<Pool>,
        ops: WorkerOps<C>,
        status: StatusSink,
        transcripts: HubTranscriptsSource,
    ) -> Self {
        Self {
            sender: Arc::new(Sender {
                pool: Arc::clone(&pool),
                ops,
                hung: Mutex::default(),
            }),
            pool,
            status,
            transcripts,
            closes: Mutex::default(),
            wait: Arc::new(|| Duration::ZERO),
            waiting: Arc::default(),
            native: None,
        }
    }

    /// Keeps a submit that finds no worker for as long as `wait` says.
    pub(super) fn waiting(self, wait: SubmitWait) -> Self {
        Self { wait, ..self }
    }

    pub(super) fn with_native(self, native: Option<NativeLedger>) -> Self {
        Self { native, ..self }
    }

    /// [`Sender::send`] under the lease in force now.
    async fn op(
        &self,
        binding: WakeBinding<'_>,
        op: ComposerOp,
        extra: Option<(&str, Value)>,
        attempt: Attempt,
    ) -> Option<u64> {
        if let Some(native) = &self.native {
            return native.apply(&self.pool, binding, op, extra).await;
        }
        let ops = self.sender.ops.under_lease(&self.pool);
        self.sender.send(&ops, binding, op, extra, attempt).await
    }

    /// Opens the seat's wait, so its next resume owes a close whatever this op's outcome.
    ///
    /// An open resets the ledger's old wait, and with it any text typed there. So an owed close
    /// goes first, within the same limit, and unless it is answered the open is not sent.
    async fn open(&self, binding: WakeBinding<'_>) {
        let _opening = Opening::begin(&self.closes, binding.session);
        let attempt = Attempt::new().skipping();
        let owed = lock(&self.closes).owed.contains(&binding.session);
        if owed
            && self
                .close(binding, WaitResolution::Ambiguous, attempt)
                .await
                .is_none()
        {
            return;
        }
        self.op(binding, ComposerOp::OpenWait, None, attempt).await;
    }

    /// Closes the seat's wait, unless the current worker answered a close with no open since.
    async fn close_resumed(&self, binding: WakeBinding<'_>, attempt: Attempt) {
        if self.native.is_some() {
            self.close(binding, WaitResolution::Resumed, attempt.once())
                .await;
            return;
        }
        let seat = binding.session;
        let current = self.sender.ops.current().map(|client| client.generation());
        let token = {
            let mut closes = lock(&self.closes);
            if let Some(generation) = current
                && closes.seats.get(&seat) == Some(&SeatClose::Answered(generation))
            {
                return;
            }
            closes.send(seat)
        };
        let answered_by = self
            .close(binding, WaitResolution::Resumed, attempt.once())
            .await;
        lock(&self.closes).settle(seat, token, answered_by);
    }

    /// Sends one close, as "ambiguous" when the seat owes one, and returns the generation that
    /// answered it. A close the worker answered with an error left the wait open, so it is still
    /// owed, as one with no answer is.
    async fn close(
        &self,
        binding: WakeBinding<'_>,
        resolution: WaitResolution,
        attempt: Attempt,
    ) -> Option<u64> {
        let seat = binding.session;
        let owed = lock(&self.closes).owed.contains(&seat);
        let outcome = match resolution {
            _ if owed => "ambiguous",
            WaitResolution::Resumed => "resumed",
            WaitResolution::Abandoned => "abandoned",
            WaitResolution::Ambiguous => "ambiguous",
        };
        let extra = Some(("outcome", json!(outcome)));
        let closing = Closing {
            closes: &self.closes,
            seat,
        };
        let answered_by = self
            .op(binding, ComposerOp::CloseWait, extra, attempt)
            .await;
        drop(closing);
        if answered_by.is_some() {
            lock(&self.closes).owed.remove(&seat);
        }
        answered_by
    }

    async fn queued(&self, binding: WakeBinding<'_>, consumed_at: DateTime<Utc>, attempt: Attempt) {
        let extra = Some(("consumed_at", json!(consumed_at.to_rfc3339())));
        self.op(
            binding,
            ComposerOp::RecordQueuedSubmit,
            extra,
            attempt.skipping(),
        )
        .await;
    }

    /// The reducer's transition, or `None` after one fixed warning.
    fn reduced(result: Result<TurnTransition, DomainError>) -> Option<TurnTransition> {
        result
            .inspect_err(|_| tracing::warn!("Turn reducer write failed"))
            .ok()
    }

    /// The latest queued prompt in the bound session's transcript, read only for keyed Claude
    /// evidence of a session on this hub's machine, and only inside the source's own folder. An
    /// unreadable or refused transcript has none, as an unreadable one has in Python.
    async fn queued_prompt(
        &self,
        binding: WakeBinding<'_>,
        evidence: &TurnEvidence,
    ) -> Option<QueuedPromptObservation> {
        if evidence.source != "claude" || evidence.provider_turn_key.is_none() {
            return None;
        }
        let transcripts = (self.transcripts)()
            .filter(|transcripts| transcripts.hub == binding.scope.machine_id)?;
        let path = self.transcript_path(binding).await?;
        let source = binding.source.to_owned();
        let (provider_turn_key, submitted_at) = tokio::task::spawn_blocking(move || {
            TailCursor::at_eof(&transcripts.folders, &source, Some(&path))
                .ok()?
                .latest_queued_prompt()
                .ok()?
        })
        .await
        .ok()??;
        Some(QueuedPromptObservation {
            provider_turn_key,
            submitted_at,
        })
    }

    /// The bound session's transcript path, read under the whole binding.
    async fn transcript_path(&self, binding: WakeBinding<'_>) -> Option<PathBuf> {
        let source = binding.source;
        let external_id = binding.external_id;
        self.pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                let row = tx
                    .query_opt(
                        "SELECT transcript_path FROM sessions
                         WHERE id = $1 AND machine_id = $2 AND project_id = $3
                           AND source = $4 AND external_id = $5",
                        &[
                            &binding.session,
                            &binding.scope.machine_id,
                            &binding.scope.project_id,
                            &source,
                            &external_id,
                        ],
                    )
                    .await?;
                Ok(row.and_then(|row| row.try_get::<_, Option<String>>(0).ok().flatten()))
            })
            .await
            .ok()
            .flatten()
            .map(PathBuf::from)
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> TurnComposer for WorkerTurnComposer<C> {
    fn submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some(native) = &self.native {
                native.submitted(&self.pool, binding, at).await;
                return Ok(());
            }
            let ops = self.sender.ops.under_lease(&self.pool);
            if !waiting::serving(&ops) && !ops.lease_lost() {
                let wait = (self.wait)();
                if !wait.is_zero() {
                    // A hook dated in the future would settle a draft typed after the submit.
                    let at = at.min(Utc::now());
                    let limit = Instant::now() + wait;
                    waiting::keep(&self.sender, &self.waiting, ops, binding, at, limit);
                    return Ok(());
                }
            }
            let attempt = Attempt::new();
            // The worker refuses a request that lacks a declared parameter, so "now" is a null.
            let now = Some(("submitted_at", Value::Null));
            let recorded = self.op(binding, ComposerOp::RecordSubmit, now, attempt);
            // A recorded submit closes the wait in the ledger itself. A false one may not have.
            if recorded.await.is_some() {
                lock(&self.closes).owed.remove(&binding.session);
            }
            Ok(())
        })
    }

    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.queued(binding, consumed_at, Attempt::new()).await;
            Ok(())
        })
    }

    fn clear_submit<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.submitted(binding, at)
    }

    fn open_wait<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.open(binding).await;
            Ok(())
        })
    }

    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.close(binding, resolution, Attempt::new().once()).await;
            Ok(())
        })
    }

    fn hold<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            // The worker blocks a composer only for a provider limit.
            if reason == BlockReason::ProviderLimit {
                let reason = Some(("reason", json!("provider_limit")));
                self.op(binding, ComposerOp::Block, reason, Attempt::new())
                    .await;
            }
            Ok(())
        })
    }

    fn begin<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            let result = begin_turn(&self.pool, binding.session, evidence, status).await;
            Ok(Self::reduced(result))
        })
    }

    fn resume<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
        tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            let queued = self.queued_prompt(binding, &evidence).await;
            let session = binding.session;
            let result = match queued.clone() {
                Some(prompt) => {
                    resumed_work_with_queued_prompt(
                        &self.pool, session, evidence, tool, prompt, status,
                    )
                    .await
                }
                None => resumed_work(&self.pool, session, evidence, tool, status).await,
            };
            let result = Self::reduced(result);
            // Both ops share one limit, because a resume runs on every tool event.
            let attempt = Attempt::new().skipping();
            if let (Some(transition), Some(prompt)) = (result, queued)
                && transition.queued_prompt_adopted
            {
                self.queued(binding, prompt.submitted_at, attempt).await;
            }
            self.close_resumed(binding, attempt).await;
            Ok(())
        })
    }

    fn end<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            // turn_lifecycle.py:490: an unknown end observes no queued prompt.
            let queued = match disposition {
                TurnDisposition::Unknown => None,
                _ => self.queued_prompt(binding, &evidence).await,
            };
            let session = binding.session;
            let result = end_turn(
                &self.pool,
                session,
                disposition,
                evidence,
                queued.clone(),
                status,
            )
            .await;
            if let (Some(transition), Some(prompt)) = (Self::reduced(result), queued)
                && transition.queued_prompt_adopted
                && disposition != TurnDisposition::UserInterrupted
            {
                self.queued(binding, prompt.submitted_at, Attempt::new())
                    .await;
            }
            let outcome = match disposition {
                TurnDisposition::Completed => Some(WaitResolution::Resumed),
                TurnDisposition::UserInterrupted => Some(WaitResolution::Abandoned),
                TurnDisposition::EndedNonUser => Some(WaitResolution::Ambiguous),
                TurnDisposition::Unknown => None,
            };
            // An ended seat may never resume, so it keeps no entry.
            lock(&self.closes).seats.remove(&session);
            if let Some(outcome) = outcome {
                self.close(binding, outcome, Attempt::new().once()).await;
            }
            Ok(())
        })
    }

    fn enter<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            // A hook without a wait token touches neither half.
            if token.is_empty() {
                return Ok(());
            }
            let status = Arc::clone(&self.status);
            let session = binding.session;
            Self::reduced(enter_wait(&self.pool, session, kind, token, evidence, status).await);
            self.open(binding).await;
            Ok(())
        })
    }

    fn resolve<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if token.is_empty() {
                return Ok(());
            }
            let status = Arc::clone(&self.status);
            let session = binding.session;
            let result =
                resolve_wait(&self.pool, session, token, resolution, evidence, status).await;
            Self::reduced(result);
            self.close(binding, resolution, Attempt::new().once()).await;
            Ok(())
        })
    }

    fn generation<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        Box::pin(async move {
            let turn = current_turn(&self.pool, binding.session)
                .await
                .map_err(|_| anyhow::anyhow!("turn generation read failed"))?;
            Ok(turn.map(|turn| turn.generation))
        })
    }
}
