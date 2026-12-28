//! The pending interaction store over `pending_interactions`, a port of Python's
//! `PendingInteractionManager` (`src/gobby/servers/pending_interactions.py`): durable rows with
//! one in-memory waiter and one timeout task per pending interaction, and the session's turn
//! wait entered at create and resolved at every settle.
//!
//! Every answer a waiter receives is Python's result dict: `{"decision", "response"}` when
//! resolved, `{"decision": "timeout"}` when expired, and `{"decision": "deny", "reason": ...}`
//! for an unknown interaction or a shutdown. No log line carries a payload or a response.
//!
//! Each settle writes its row first, then the turn wait, then wakes the waiter (N5). One
//! store-wide turn gate serializes every create and settle that writes a turn wait, and each
//! gated section runs in its own task, so a caller that goes away cannot leave a committed row
//! without its turn write.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::Context as _;
use chrono::Utc;
use gobby_agents::turn::{TurnEvidence, TurnReducer, WaitKind, WaitResolution};
use gobby_core::postgres_pool::{FenceCapture, LockTarget, Pool, TransactionError};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout_at};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::IngressAuthority;

/// Python's `max_retries` for a create that races another create of the same session and kind.
const CREATE_TRIES: u32 = 3;
/// Python's back-off unit: the retry after attempt `n` (from 1) waits `n` times this.
const CREATE_BACKOFF: Duration = Duration::from_millis(50);

pub(super) const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(26);

struct PendingInteractionsLock;

impl LockTarget for PendingInteractionsLock {
    fn priority(&self) -> i32 {
        0
    }

    fn keys(&self) -> Vec<String> {
        vec!["pending_interactions".to_owned()]
    }
}

const SUPERSEDE: &str = "UPDATE pending_interactions SET status = 'expired', \
    decision = 'timeout', resolved_at = CURRENT_TIMESTAMP \
    WHERE session_id = $1 AND kind = $2 AND status = 'pending' \
    RETURNING id, session_id, provider";
const INSERT: &str = "INSERT INTO pending_interactions \
    (id, session_id, kind, provider, tool_name, payload_json, status, timeout_seconds) \
    VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7)";
const RESOLVE: &str = "UPDATE pending_interactions SET status = 'resolved', decision = $2, \
    response_json = $3, resolved_at = CURRENT_TIMESTAMP WHERE id = $1 AND status = 'pending' \
    RETURNING session_id, kind, provider";
/// [`RESOLVE`] for a held tool of session `$4` in project `$5`.
const RESOLVE_TOOL: &str = "UPDATE pending_interactions SET status = 'resolved', decision = $2, \
    response_json = $3, resolved_at = CURRENT_TIMESTAMP WHERE id = $1 AND status = 'pending' \
    AND kind = 'tool' AND session_id = $4 \
    AND EXISTS (SELECT 1 FROM sessions WHERE sessions.id = $4 AND sessions.project_id = $5) \
    RETURNING session_id, kind, provider";
const EXPIRE: &str = "UPDATE pending_interactions SET status = 'expired', \
    decision = 'timeout', resolved_at = CURRENT_TIMESTAMP WHERE id = $1 AND status = 'pending' \
    RETURNING session_id, provider";
const COUNT_PENDING: &str = "SELECT count(*) FROM pending_interactions \
    WHERE session_id = $1 AND status = 'pending'";
const PENDING_ROWS: &str = "SELECT id, kind, provider, tool_name, payload_json \
    FROM pending_interactions WHERE session_id = $1 AND status = 'pending' \
    AND EXISTS (SELECT 1 FROM sessions WHERE sessions.id = $1 AND sessions.project_id = $2) \
    ORDER BY created_at DESC";
const EXPIRE_ALL: &str = "WITH expired AS (UPDATE pending_interactions SET status = 'expired', \
    decision = 'timeout', resolved_at = CURRENT_TIMESTAMP WHERE status = 'pending' \
    RETURNING id, session_id, kind, provider, created_at) \
    SELECT id, session_id, kind, provider FROM expired ORDER BY created_at ASC, id ASC";

/// What [`PendingInteractionStore::create`] records (Python's `create` keyword arguments).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NewInteraction<'a> {
    pub session_id: Uuid,
    /// `tool`, `plan` or `ask_user`.
    pub kind: &'a str,
    /// The CLI the session runs, stored as `provider`.
    pub provider: &'a str,
    pub tool_name: Option<&'a str>,
    pub payload: &'a Value,
    /// Python's default is 300.
    pub timeout_seconds: u32,
}

/// An owned copy of a [`NewInteraction`], for the create's own task.
struct Request {
    session_id: Uuid,
    kind: String,
    provider: String,
    tool_name: Option<String>,
    payload: Value,
    timeout_seconds: u32,
}

impl From<NewInteraction<'_>> for Request {
    fn from(request: NewInteraction<'_>) -> Self {
        Self {
            session_id: request.session_id,
            kind: request.kind.to_owned(),
            provider: request.provider.to_owned(),
            tool_name: request.tool_name.map(str::to_owned),
            payload: request.payload.clone(),
            timeout_seconds: request.timeout_seconds,
        }
    }
}

/// A pending row [`PendingInteractionStore::expire_all_pending`] expired. Its turn wait has
/// already been abandoned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContext {
    pub id: Uuid,
    pub session_id: Uuid,
    pub kind: String,
    pub provider: String,
}

/// One interaction's in-memory answer channel. The sender fires once; the receiver goes to
/// the first [`PendingInteractionStore::wait`].
struct Waiter {
    wake: Option<oneshot::Sender<Value>>,
    answer: Option<oneshot::Receiver<Value>>,
}

#[derive(Default)]
struct Live {
    waiters: HashMap<Uuid, Waiter>,
    timeouts: HashMap<Uuid, AbortHandle>,
    /// Interactions whose timeout could not expire their row: their turn wait is abandoned and
    /// their waiter has the timeout, so a later resolve must change nothing. An id leaves the
    /// set when its row becomes terminal through this store.
    timed_out: HashSet<Uuid>,
}

impl Live {
    /// Stops the interaction's timeout task and sends its waiter `answer`. A waiter nobody has
    /// waited on yet stays until its wait takes the answer, as Python's resolved future does.
    /// One whose wait already holds the receiver is dropped here, which is what clears a
    /// cancelled wait. Python pops it at the cancel; here it goes when its row settles through
    /// this store, normally at its timeout, or else at cleanup.
    fn settle(&mut self, id: Uuid, answer: Value) {
        if let Some(timeout) = self.timeouts.remove(&id) {
            timeout.abort();
        }
        let Some(waiter) = self.waiters.get_mut(&id) else {
            return;
        };
        if let Some(wake) = waiter.wake.take() {
            let _ = wake.send(answer);
        }
        if waiter.answer.is_none() {
            self.waiters.remove(&id);
        }
    }

    /// Sends every waiter `answer`, then forgets every waiter, every timed-out mark and every
    /// timeout task.
    fn settle_all(&mut self, answer: &Value) {
        for (_, waiter) in self.waiters.drain() {
            if let Some(wake) = waiter.wake {
                let _ = wake.send(answer.clone());
            }
        }
        for (_, timeout) in self.timeouts.drain() {
            timeout.abort();
        }
        self.timed_out.clear();
    }
}

fn timeout_answer() -> Value {
    json!({"decision": "timeout"})
}

fn deny(reason: &str) -> Value {
    json!({"decision": "deny", "reason": reason})
}

/// Python's truthiness, for `json.dumps(response) if response else None`.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Python's `_resolve_lifecycle_wait` table: how a settled interaction resolves its turn wait.
/// A timeout, or a refused plan, abandons; a known answer resumes, a plain deny included;
/// anything else is ambiguous.
pub fn wait_resolution(kind: &str, decision: &str) -> WaitResolution {
    match decision {
        "timeout" => WaitResolution::Abandoned,
        "abandon" | "cancel" | "decline" | "deny" | "reject" if kind == "plan" => {
            WaitResolution::Abandoned
        }
        "answer" | "approve" | "approve_always" | "allow" | "decline" | "deny" | "reject"
        | "request_changes" | "submit" => WaitResolution::Resumed,
        _ => WaitResolution::Ambiguous,
    }
}

/// Python's `_lifecycle_wait_kind`.
fn wait_kind(kind: &str) -> WaitKind {
    match kind {
        "ask_user" | "question" | "input" => WaitKind::Input,
        _ => WaitKind::Approval,
    }
}

/// Python's lifecycle evidence: the provider names the source and the interaction id is the
/// request id.
fn evidence(provider: &str, id: Uuid) -> TurnEvidence {
    TurnEvidence {
        source: format!("pending_interaction:{provider}"),
        generation: None,
        provider_turn_key: None,
        request_id: Some(id.to_string()),
        cursor: None,
        event_time: Utc::now(),
    }
}

/// One created interaction, handed to its creator. [`Held::wait`] waits for its answer; dropping
/// it unwaited forgets its waiter, so no answer channel outlives a creator that went away. The
/// row stays pending until its timeout, which expires it and abandons its turn wait.
pub struct Held {
    store: Arc<PendingInteractionStore>,
    id: Uuid,
    armed: bool,
}

impl Held {
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Waits for the answer, as [`PendingInteractionStore::wait`] does. Its first poll takes the
    /// answer receiver before any await, so the guard is disarmed only once the wait owns it.
    pub async fn wait(mut self) -> Value {
        self.armed = false;
        self.store.wait(self.id).await
    }

    /// Keeps the waiter for a later [`PendingInteractionStore::wait`] by id.
    pub(super) fn detach(mut self) -> Uuid {
        self.armed = false;
        self.id
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.armed {
            self.store.forget_unclaimed(self.id);
        }
    }
}

fn unique_violation(error: &TransactionError) -> bool {
    matches!(error, TransactionError::Server(error)
        if error.code() == Some(&SqlState::UNIQUE_VIOLATION))
}

/// Counts a caller queued on the turn gate until it acquires the gate or goes away.
#[cfg(test)]
struct Queued<'a>(&'a std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl<'a> Queued<'a> {
    fn new(count: &'a std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count)
    }
}

#[cfg(test)]
impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The process-wide store. Build one with [`PendingInteractionStore::new`] and share the `Arc`.
pub struct PendingInteractionStore {
    pool: Arc<Pool>,
    turns: Arc<dyn TurnReducer>,
    live: Mutex<Live>,
    /// Held from before a row statement until its turn write and waiter wake are done.
    gate: tokio::sync::Mutex<()>,
    /// An insert whose commit is unknown: no new hold, but running ones still settle.
    withdrawn: AtomicBool,
    /// Shut down by [`Self::stop`]: no new hold and no settle.
    stopped: AtomicBool,
    #[cfg(test)]
    contenders: std::sync::atomic::AtomicUsize,
}

impl PendingInteractionStore {
    pub fn new(pool: Arc<Pool>, turns: Arc<dyn TurnReducer>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            turns,
            live: Mutex::new(Live::default()),
            gate: tokio::sync::Mutex::new(()),
            withdrawn: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            #[cfg(test)]
            contenders: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Never held across an await.
    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn timeout_handle(&self, id: Uuid) -> Option<AbortHandle> {
        self.live().timeouts.get(&id).cloned()
    }

    async fn enter_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        let _queued = Queued::new(&self.contenders);
        self.gate.lock().await
    }

    #[cfg(test)]
    pub(super) fn waiter_count(&self) -> usize {
        self.live().waiters.len()
    }

    /// Callers queued on the turn gate: counted up just before an acquisition and down once
    /// it is acquired.
    #[cfg(test)]
    pub(super) fn gate_contenders(&self) -> usize {
        self.contenders.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Interactions whose timeout could not expire their row and are not yet terminal.
    #[cfg(test)]
    pub(super) fn timed_out_count(&self) -> usize {
        self.live().timed_out.len()
    }

    /// Forgets the waiter of an interaction whose creator never waited on it.
    pub(super) fn forget_unclaimed(&self, id: Uuid) {
        let mut live = self.live();
        if live
            .waiters
            .get(&id)
            .is_some_and(|waiter| waiter.answer.is_some())
        {
            live.waiters.remove(&id);
        }
    }

    /// Resolves the session's turn wait for `id`. A failure is logged as fixed text with the
    /// interaction id; the caller still wakes the waiter.
    async fn resolve_turn(
        &self,
        session_id: Uuid,
        id: Uuid,
        provider: &str,
        resolution: WaitResolution,
    ) {
        let token = id.to_string();
        let written = self
            .turns
            .resolve_wait(session_id, &token, resolution, evidence(provider, id))
            .await;
        if written.is_err() {
            // The error is left out: its text can name the hub's address.
            tracing::warn!(
                interaction_id = %id,
                "pending interaction turn wait could not be resolved"
            );
        }
    }

    /// Expires every pending row of the same session and kind, inserts the new row as
    /// `pending`, enters its turn wait, and starts its waiter and timeout task. A unique-index
    /// race is retried after superseding again, three tries at 50 ms times the attempt
    /// (Python's figures). The work runs in its own task, so it completes whatever becomes of
    /// the caller; a [`Held`] the caller never receives forgets its waiter.
    pub async fn create(self: &Arc<Self>, request: NewInteraction<'_>) -> anyhow::Result<Held> {
        self.create_owned(
            request,
            None,
            Instant::now() + DEFAULT_WRITE_TIMEOUT,
            DEFAULT_WRITE_TIMEOUT,
        )
        .await
    }

    pub(super) async fn create_admitted(
        self: &Arc<Self>,
        request: NewInteraction<'_>,
        authority: IngressAuthority,
        deadline: Instant,
        write_timeout: Duration,
    ) -> anyhow::Result<Held> {
        self.create_owned(request, Some(authority), deadline, write_timeout)
            .await
    }

    pub(super) fn available(&self) -> bool {
        !self.withdrawn.load(Ordering::Acquire) && !self.stopped()
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    async fn create_owned(
        self: &Arc<Self>,
        request: NewInteraction<'_>,
        authority: Option<IngressAuthority>,
        deadline: Instant,
        write_timeout: Duration,
    ) -> anyhow::Result<Held> {
        let request = Request::from(request);
        let store = Arc::clone(self);
        let captured_fence = match &authority {
            Some(IngressAuthority::Native(capture)) => Some(capture.clone()),
            Some(IngressAuthority::Worker(_)) | None => FenceCapture::current(),
        };
        let work = async move {
            store
                .create_gated(request, authority, deadline, write_timeout)
                .await
        };
        tokio::spawn(async move {
            match captured_fence {
                Some(capture) => capture.scope(work).await,
                None => work.await,
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("pending interaction create stopped"))?
    }

    async fn create_gated(
        self: Arc<Self>,
        request: Request,
        authority: Option<IngressAuthority>,
        deadline: Instant,
        write_timeout: Duration,
    ) -> anyhow::Result<Held> {
        let id = Uuid::new_v4();
        let timeout_seconds =
            i32::try_from(request.timeout_seconds).context("interaction timeout out of range")?;
        let _gate = timeout_at(deadline, self.enter_gate()).await?;
        anyhow::ensure!(self.available(), "pending interaction store withdrawn");
        let superseded = self
            .insert(
                id,
                &request,
                timeout_seconds,
                authority.as_ref(),
                deadline,
                write_timeout,
            )
            .await?;
        // The gate keeps a concurrent settlement from preceding this waiter.
        let (wake, answer) = oneshot::channel();
        self.live().waiters.insert(
            id,
            Waiter {
                wake: Some(wake),
                answer: Some(answer),
            },
        );
        for (previous, session_id, provider) in superseded {
            self.resolve_turn(session_id, previous, &provider, WaitResolution::Abandoned)
                .await;
            let mut live = self.live();
            live.timed_out.remove(&previous);
            live.settle(previous, timeout_answer());
        }
        let token = id.to_string();
        let entered = self
            .turns
            .enter_wait(
                request.session_id,
                wait_kind(&request.kind),
                &token,
                evidence(&request.provider, id),
            )
            .await;
        if entered.is_err() {
            // The wait was never entered, so the undo writes no turn wait. Best effort: a row
            // left pending here is expired at its next startup.
            let _ = self.expire_row(id).await;
            self.live().waiters.remove(&id);
            anyhow::bail!("pending interaction turn wait could not be entered");
        }
        let store = Arc::downgrade(&self);
        let seconds = u64::from(request.timeout_seconds);
        let (session_id, provider) = (request.session_id, request.provider);
        let mut live = self.live();
        // Spawned under the lock, so the task's own removal waits for this insert.
        let timeout = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            Self::time_out(&store, id, session_id, &provider).await;
        });
        live.timeouts.insert(id, timeout.abort_handle());
        // A stop at its bound may already have woken the waiters that existed then.
        if self.stopped() {
            live.settle(id, deny("daemon_shutdown"));
        }
        drop(live);
        Ok(Held {
            store: Arc::clone(&self),
            id,
            armed: true,
        })
    }

    /// Supersede and insert in one transaction; answers each superseded id with its session
    /// and provider.
    async fn insert(
        &self,
        id: Uuid,
        request: &Request,
        timeout_seconds: i32,
        authority: Option<&IngressAuthority>,
        deadline: Instant,
        write_timeout: Duration,
    ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
        let worker = match authority {
            Some(IngressAuthority::Worker(worker)) => Some(worker),
            Some(IngressAuthority::Native(capture)) => {
                anyhow::ensure!(
                    capture.is_armed_for(&self.pool),
                    "pending interaction lease unavailable"
                );
                None
            }
            None => None,
        };
        let mut attempt = 1;
        loop {
            let outcome = self
                .pool
                .transaction_finalizing_until(
                    deadline,
                    write_timeout,
                    Some(&PendingInteractionsLock),
                    authority.is_some(),
                    async |txn| {
                        require_worker(worker)?;
                        let superseded = txn
                            .query(SUPERSEDE, &[&request.session_id, &request.kind])
                            .await?
                            .iter()
                            .map(
                                |row| -> Result<(Uuid, Uuid, String), tokio_postgres::Error> {
                                    Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
                                },
                            )
                            .collect::<Result<Vec<_>, _>>()?;
                        require_worker(worker)?;
                        txn.execute(
                            INSERT,
                            &[
                                &id,
                                &request.session_id,
                                &request.kind,
                                &request.provider,
                                &request.tool_name,
                                &request.payload,
                                &timeout_seconds,
                            ],
                        )
                        .await?;
                        let permit = match worker {
                            Some(worker) => {
                                Some(worker.finalize_interaction(deadline).await.context(
                                    "pending interaction worker finalization unavailable",
                                )?)
                            }
                            None => None,
                        };
                        Ok::<_, anyhow::Error>((superseded, permit))
                    },
                )
                .await;
            match outcome {
                Ok((superseded, _permit)) => return Ok(superseded),
                Err(error)
                    if error
                        .downcast_ref::<TransactionError>()
                        .is_some_and(unique_violation)
                        && attempt < CREATE_TRIES =>
                {
                    timeout_at(deadline, tokio::time::sleep(CREATE_BACKOFF * attempt)).await?;
                    attempt += 1;
                }
                Err(error) => {
                    if matches!(
                        error.downcast_ref(),
                        Some(
                            TransactionError::IndeterminateCommit(_)
                                | TransactionError::IndeterminateCommitTimeout
                        )
                    ) {
                        self.withdrawn.store(true, Ordering::Release);
                    }
                    return Err(error).context("pending interaction insert failed");
                }
            }
        }
    }

    /// The timeout task's end: under the gate, expires the row. On a failed expire it still
    /// abandons the turn wait, with the session and provider captured at create, marks the
    /// interaction timed out and wakes the waiter with timeout, so a hold never outlives its
    /// timeout and a later answer resumes nothing.
    async fn time_out(store: &Weak<Self>, id: Uuid, session_id: Uuid, provider: &str) {
        let Some(store) = store.upgrade() else {
            return;
        };
        // This task is ending; a later settle must not abort it mid-expire.
        store.live().timeouts.remove(&id);
        let _gate = store.enter_gate().await;
        if store.stopped() {
            return;
        }
        if store.expire_locked(id).await.is_err() {
            // The error is left out: its text can name the hub's address.
            tracing::warn!(
                interaction_id = %id,
                "pending interaction timeout could not expire its row"
            );
            store
                .resolve_turn(session_id, id, provider, WaitResolution::Abandoned)
                .await;
            let mut live = store.live();
            live.timed_out.insert(id);
            live.settle(id, timeout_answer());
        }
    }

    /// Waits for the interaction's answer. An interaction with no waiter answers
    /// `{"decision": "deny", "reason": "unknown_interaction"}`.
    pub async fn wait(&self, interaction_id: Uuid) -> Value {
        let answer = self
            .live()
            .waiters
            .get_mut(&interaction_id)
            .and_then(|waiter| waiter.answer.take());
        let Some(answer) = answer else {
            return deny("unknown_interaction");
        };
        // A sender dropped unanswered never allows.
        let answer = answer.await.unwrap_or_else(|_| deny("unknown_interaction"));
        self.live().waiters.remove(&interaction_id);
        answer
    }

    /// Resolves a pending row, resolves its turn wait by [`wait_resolution`], and wakes its
    /// waiter with `{"decision", "response"}`; `false` when the row is no longer pending or its
    /// timeout already answered. An absent or empty response is stored as NULL, as Python's
    /// `json.dumps(response) if response else None`. The work runs in its own task under the
    /// caller's lease, so an answer admitted under a lost lease resolves nothing.
    pub async fn resolve(
        self: &Arc<Self>,
        interaction_id: Uuid,
        decision: &str,
        response: Option<Value>,
    ) -> anyhow::Result<bool> {
        self.resolve_owned(interaction_id, decision, response, None)
            .await
    }

    /// [`Self::resolve`] for a tool held by `session_id` in `project_id`. Any other row, or one
    /// no longer pending, answers `false` and keeps its state.
    pub async fn resolve_tool(
        self: &Arc<Self>,
        interaction_id: Uuid,
        decision: &str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> anyhow::Result<bool> {
        self.resolve_owned(
            interaction_id,
            decision,
            None,
            Some((session_id, project_id)),
        )
        .await
    }

    async fn resolve_owned(
        self: &Arc<Self>,
        interaction_id: Uuid,
        decision: &str,
        response: Option<Value>,
        tool_of: Option<(Uuid, Uuid)>,
    ) -> anyhow::Result<bool> {
        let store = Arc::clone(self);
        let decision = decision.to_owned();
        tokio::spawn(FenceCapture::carry(async move {
            let _gate = store.enter_gate().await;
            anyhow::ensure!(!store.stopped(), "pending interaction store stopped");
            store
                .resolve_locked(interaction_id, &decision, response, tool_of)
                .await
        }))
        .await
        .map_err(|_| anyhow::anyhow!("pending interaction resolve stopped"))?
    }

    async fn resolve_locked(
        &self,
        interaction_id: Uuid,
        decision: &str,
        response: Option<Value>,
        tool_of: Option<(Uuid, Uuid)>,
    ) -> anyhow::Result<bool> {
        if self.live().timed_out.contains(&interaction_id) {
            return Ok(false);
        }
        let stored = response.as_ref().filter(|response| truthy(response));
        let row = self
            .pool
            .transaction(None, async |txn| match &tool_of {
                Some((session, project)) => {
                    txn.query_opt(
                        RESOLVE_TOOL,
                        &[&interaction_id, &decision, &stored, session, project],
                    )
                    .await
                }
                None => {
                    txn.query_opt(RESOLVE, &[&interaction_id, &decision, &stored])
                        .await
                }
            })
            .await
            .context("pending interaction resolve failed")?;
        let Some(row) = row else {
            return Ok(false);
        };
        let session_id: Uuid = row.try_get(0)?;
        let kind: String = row.try_get(1)?;
        let provider: String = row.try_get(2)?;
        self.resolve_turn(
            session_id,
            interaction_id,
            &provider,
            wait_resolution(&kind, decision),
        )
        .await;
        self.live().settle(
            interaction_id,
            json!({"decision": decision, "response": response}),
        );
        Ok(true)
    }

    /// Expires a pending row (`expired`, decision `timeout`), abandons its turn wait and wakes
    /// its waiter with `{"decision": "timeout"}`. A row no longer pending is left alone.
    pub async fn expire(self: &Arc<Self>, interaction_id: Uuid) -> anyhow::Result<()> {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let _gate = store.enter_gate().await;
            if store.stopped() {
                return Ok(());
            }
            store.expire_locked(interaction_id).await
        })
        .await
        .map_err(|_| anyhow::anyhow!("pending interaction expire stopped"))?
    }

    /// The row update of an expire: the session and provider of a row it expired.
    async fn expire_row(&self, interaction_id: Uuid) -> anyhow::Result<Option<(Uuid, String)>> {
        let row = self
            .pool
            .transaction(None, async |txn| {
                txn.query_opt(EXPIRE, &[&interaction_id]).await
            })
            .await
            .context("pending interaction expire failed")?;
        row.map(|row| -> anyhow::Result<(Uuid, String)> { Ok((row.try_get(0)?, row.try_get(1)?)) })
            .transpose()
    }

    /// [`Self::expire`] with the turn gate already held.
    async fn expire_locked(&self, interaction_id: Uuid) -> anyhow::Result<()> {
        let Some((session_id, provider)) = self.expire_row(interaction_id).await? else {
            return Ok(());
        };
        self.resolve_turn(
            session_id,
            interaction_id,
            &provider,
            WaitResolution::Abandoned,
        )
        .await;
        let mut live = self.live();
        live.timed_out.remove(&interaction_id);
        live.settle(interaction_id, timeout_answer());
        Ok(())
    }

    /// The session's pending rows (Python's `count_pending`).
    pub async fn count_pending(&self, session_id: Uuid) -> anyhow::Result<u64> {
        let count: i64 = self
            .pool
            .transaction(None, async |txn| {
                txn.query_one(COUNT_PENDING, &[&session_id])
                    .await?
                    .try_get(0)
                    .map_err(TransactionError::from)
            })
            .await
            .context("pending interaction count failed")?;
        u64::try_from(count).context("negative pending interaction count")
    }

    /// The latest pending row of each kind for the session, newest first, as Python's
    /// `rebroadcast` shapes it: `interaction_id`, `kind`, `provider`, `tool_name`, then the
    /// payload's own keys. A session of another project has none.
    pub async fn rebroadcast(
        &self,
        session_id: Uuid,
        project_id: Uuid,
    ) -> anyhow::Result<Vec<Map<String, Value>>> {
        let rows = self
            .pool
            .transaction(None, async |txn| {
                txn.query(PENDING_ROWS, &[&session_id, &project_id]).await
            })
            .await
            .context("pending interaction rebroadcast failed")?;
        let mut kinds: Vec<String> = Vec::new();
        let mut shaped = Vec::new();
        for row in rows {
            let kind: String = row.try_get(1)?;
            if kinds.contains(&kind) {
                continue;
            }
            let mut fields = Map::new();
            fields.insert(
                "interaction_id".into(),
                Value::String(row.try_get::<_, Uuid>(0)?.to_string()),
            );
            fields.insert("kind".into(), Value::String(kind.clone()));
            fields.insert("provider".into(), Value::String(row.try_get(2)?));
            fields.insert(
                "tool_name".into(),
                row.try_get::<_, Option<String>>(3)?
                    .map_or(Value::Null, Value::String),
            );
            if let Value::Object(payload) = row.try_get::<_, Value>(4)? {
                fields.extend(payload);
            }
            kinds.push(kind);
            shaped.push(fields);
        }
        Ok(shaped)
    }

    /// Startup: expires every pending row, abandons each expired row's turn wait oldest first,
    /// then wakes every in-memory waiter with `{"decision": "timeout"}`, stops every timeout
    /// task, and answers the rows it expired.
    pub async fn expire_all_pending(&self) -> anyhow::Result<Vec<PendingContext>> {
        self.expire_all_pending_within(DEFAULT_WRITE_TIMEOUT).await
    }

    pub(super) async fn expire_all_pending_within(
        &self,
        write_timeout: Duration,
    ) -> anyhow::Result<Vec<PendingContext>> {
        let deadline = Instant::now() + write_timeout;
        let _gate = timeout_at(deadline, self.enter_gate()).await?;
        anyhow::ensure!(self.available(), "pending interaction store withdrawn");
        let rows = self
            .pool
            .transaction_finalizing_until(
                deadline,
                write_timeout,
                Some(&PendingInteractionsLock),
                false,
                async |txn| Ok(txn.query(EXPIRE_ALL, &[]).await?),
            )
            .await
            .context("pending interaction startup expiry failed")?;
        let expired = rows
            .iter()
            .map(|row| -> anyhow::Result<PendingContext> {
                Ok(PendingContext {
                    id: row.try_get(0)?,
                    session_id: row.try_get(1)?,
                    kind: row.try_get(2)?,
                    provider: row.try_get(3)?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>();
        if let Ok(expired) = &expired {
            for row in expired {
                self.resolve_turn(
                    row.session_id,
                    row.id,
                    &row.provider,
                    WaitResolution::Abandoned,
                )
                .await;
            }
        }
        self.live().settle_all(&timeout_answer());
        expired
    }

    /// Shutdown: wakes every waiter with `{"decision": "deny", "reason": "daemon_shutdown"}` and
    /// stops every timeout task. Rows and turn waits are left as they are.
    pub fn cleanup(&self) {
        self.live().settle_all(&deny("daemon_shutdown"));
    }

    /// Shutdown within `bound`: ends the running work, refuses later work and wakes every
    /// remaining waiter as [`Self::cleanup`] does. Work still running at `bound` is not waited
    /// for.
    pub async fn stop(&self, bound: Duration) {
        let _gate = tokio::time::timeout(bound, self.enter_gate()).await;
        self.stopped.store(true, Ordering::Release);
        self.cleanup();
    }
}

fn require_worker(
    worker: Option<&crate::front_door::worker_admission::LegFence>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        worker.is_none_or(|worker| worker.allows_interaction()),
        "pending interaction worker unavailable"
    );
    Ok(())
}
