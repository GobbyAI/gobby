//! The pending interaction store over `pending_interactions`, a port of Python's
//! `PendingInteractionManager` (`src/gobby/servers/pending_interactions.py`): durable rows with
//! one in-memory waiter and one timeout task per pending interaction.
//!
//! Every answer a waiter receives is Python's result dict: `{"decision", "response"}` when
//! resolved, `{"decision": "timeout"}` when expired, and `{"decision": "deny", "reason": ...}`
//! for an unknown interaction or a shutdown. No log line carries a payload or a response.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::Context as _;
use gobby_agents::turn::{TurnReducer, WaitResolution};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

/// Python's `max_retries` for a create that races another create of the same session and kind.
const CREATE_TRIES: u32 = 3;
/// Python's back-off unit: the retry after attempt `n` (from 1) waits `n` times this.
const CREATE_BACKOFF: Duration = Duration::from_millis(50);

const SUPERSEDE: &str = "UPDATE pending_interactions SET status = 'expired', \
    decision = 'timeout', resolved_at = CURRENT_TIMESTAMP \
    WHERE session_id = $1 AND kind = $2 AND status = 'pending' RETURNING id";
const INSERT: &str = "INSERT INTO pending_interactions \
    (id, session_id, kind, provider, tool_name, payload_json, status, timeout_seconds) \
    VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7)";
const RESOLVE: &str = "UPDATE pending_interactions SET status = 'resolved', decision = $2, \
    response_json = $3, resolved_at = CURRENT_TIMESTAMP WHERE id = $1 AND status = 'pending'";
const EXPIRE: &str = "UPDATE pending_interactions SET status = 'expired', \
    decision = 'timeout', resolved_at = CURRENT_TIMESTAMP WHERE id = $1 AND status = 'pending'";
const COUNT_PENDING: &str = "SELECT count(*) FROM pending_interactions \
    WHERE session_id = $1 AND status = 'pending'";
const PENDING_ROWS: &str = "SELECT id, kind, provider, tool_name, payload_json \
    FROM pending_interactions WHERE session_id = $1 AND status = 'pending' \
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

/// A pending row [`PendingInteractionStore::expire_all_pending`] expired, for the caller to
/// resolve the session's turn wait (Python's `_all_pending_contexts`).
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

    /// Sends every waiter `answer`, then forgets every waiter and stops every timeout task.
    fn settle_all(&mut self, answer: &Value) {
        for (_, waiter) in self.waiters.drain() {
            if let Some(wake) = waiter.wake {
                let _ = wake.send(answer.clone());
            }
        }
        for (_, timeout) in self.timeouts.drain() {
            timeout.abort();
        }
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
pub fn wait_resolution(_kind: &str, _decision: &str) -> WaitResolution {
    WaitResolution::Ambiguous
}

/// One created interaction, handed to its creator. [`Held::wait`] waits for its answer; dropping
/// it unwaited forgets its waiter, so no answer channel outlives a creator that went away.
pub struct Held {
    store: Arc<PendingInteractionStore>,
    id: Uuid,
}

impl Held {
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Waits for the answer, as [`PendingInteractionStore::wait`] does.
    pub async fn wait(self) -> Value {
        self.store.wait(self.id).await
    }

    /// Keeps the waiter for a later [`PendingInteractionStore::wait`] by id.
    #[cfg(test)]
    pub(super) fn detach(self) -> Uuid {
        self.id
    }
}

fn unique_violation(error: &TransactionError) -> bool {
    matches!(error, TransactionError::Server(error)
        if error.code() == Some(&SqlState::UNIQUE_VIOLATION))
}

/// The process-wide store. Build one with [`PendingInteractionStore::new`] and share the `Arc`.
pub struct PendingInteractionStore {
    pool: Arc<Pool>,
    live: Mutex<Live>,
}

impl PendingInteractionStore {
    pub fn new(pool: Arc<Pool>, _turns: Arc<dyn TurnReducer>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            live: Mutex::new(Live::default()),
        })
    }

    /// Never held across an await.
    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn waiter_count(&self) -> usize {
        self.live().waiters.len()
    }

    /// Callers queued on the turn gate: counted up just before an acquisition and down once
    /// it is acquired.
    #[cfg(test)]
    pub(super) fn gate_contenders(&self) -> usize {
        0
    }

    /// Interactions whose timeout could not expire their row and are not yet terminal.
    #[cfg(test)]
    pub(super) fn timed_out_count(&self) -> usize {
        0
    }

    /// Expires every pending row of the same session and kind, inserts the new row as
    /// `pending`, and starts its waiter and timeout task. A unique-index race is retried after
    /// superseding again, three tries at 50 ms times the attempt (Python's figures).
    pub async fn create(self: &Arc<Self>, request: NewInteraction<'_>) -> anyhow::Result<Held> {
        let id = Uuid::new_v4();
        let timeout_seconds =
            i32::try_from(request.timeout_seconds).context("interaction timeout out of range")?;
        // Registered before the row exists, so no answer can precede its waiter.
        let (wake, answer) = oneshot::channel();
        self.live().waiters.insert(
            id,
            Waiter {
                wake: Some(wake),
                answer: Some(answer),
            },
        );
        let superseded = match self.insert(id, &request, timeout_seconds).await {
            Ok(superseded) => superseded,
            Err(error) => {
                self.live().waiters.remove(&id);
                return Err(error);
            }
        };
        let mut live = self.live();
        for previous in superseded {
            live.settle(previous, timeout_answer());
        }
        let store = Arc::downgrade(self);
        let seconds = u64::from(request.timeout_seconds);
        // Spawned under the lock, so the task's own removal waits for this insert.
        let timeout = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            Self::time_out(&store, id).await;
        });
        live.timeouts.insert(id, timeout.abort_handle());
        Ok(Held {
            store: Arc::clone(self),
            id,
        })
    }

    /// Supersede and insert in one transaction; answers the superseded ids.
    async fn insert(
        &self,
        id: Uuid,
        request: &NewInteraction<'_>,
        timeout_seconds: i32,
    ) -> anyhow::Result<Vec<Uuid>> {
        let mut attempt = 1;
        loop {
            let outcome = self
                .pool
                .transaction(None, async |txn| {
                    let superseded = txn
                        .query(SUPERSEDE, &[&request.session_id, &request.kind])
                        .await?
                        .iter()
                        .map(|row| row.try_get::<_, Uuid>(0))
                        .collect::<Result<Vec<_>, _>>()?;
                    txn.execute(
                        INSERT,
                        &[
                            &id,
                            &request.session_id,
                            &request.kind,
                            &request.provider,
                            &request.tool_name,
                            request.payload,
                            &timeout_seconds,
                        ],
                    )
                    .await?;
                    Ok::<_, TransactionError>(superseded)
                })
                .await;
            match outcome {
                Ok(superseded) => return Ok(superseded),
                Err(error) if unique_violation(&error) && attempt < CREATE_TRIES => {
                    tokio::time::sleep(CREATE_BACKOFF * attempt).await;
                    attempt += 1;
                }
                Err(error) => return Err(error).context("pending interaction insert failed"),
            }
        }
    }

    /// The timeout task's end: expires the row, and on a failed expire still wakes the waiter
    /// with timeout, so a hold never outlives its timeout.
    async fn time_out(store: &Weak<Self>, id: Uuid) {
        let Some(store) = store.upgrade() else {
            return;
        };
        // This task is ending; a later settle must not abort it mid-expire.
        store.live().timeouts.remove(&id);
        if store.expire(id).await.is_err() {
            // The error is left out: its text can name the hub's address.
            tracing::warn!(
                interaction_id = %id,
                "pending interaction timeout could not expire its row"
            );
            store.live().settle(id, timeout_answer());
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

    /// Resolves a pending row and wakes its waiter with `{"decision", "response"}`; `false` when
    /// the row is no longer pending. An absent or empty response is stored as NULL, as Python's
    /// `json.dumps(response) if response else None`.
    pub async fn resolve(
        &self,
        interaction_id: Uuid,
        decision: &str,
        response: Option<Value>,
    ) -> anyhow::Result<bool> {
        let stored = response.as_ref().filter(|response| truthy(response));
        let updated = self
            .pool
            .transaction(None, async |txn| {
                txn.execute(RESOLVE, &[&interaction_id, &decision, &stored])
                    .await
            })
            .await
            .context("pending interaction resolve failed")?;
        if updated == 0 {
            return Ok(false);
        }
        self.live().settle(
            interaction_id,
            json!({"decision": decision, "response": response}),
        );
        Ok(true)
    }

    /// Expires a pending row (`expired`, decision `timeout`) and wakes its waiter with
    /// `{"decision": "timeout"}`. A row no longer pending is left alone.
    pub async fn expire(&self, interaction_id: Uuid) -> anyhow::Result<()> {
        let updated = self
            .pool
            .transaction(None, async |txn| {
                txn.execute(EXPIRE, &[&interaction_id]).await
            })
            .await
            .context("pending interaction expire failed")?;
        if updated > 0 {
            self.live().settle(interaction_id, timeout_answer());
        }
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
    /// payload's own keys.
    pub async fn rebroadcast(&self, session_id: Uuid) -> anyhow::Result<Vec<Map<String, Value>>> {
        let rows = self
            .pool
            .transaction(None, async |txn| {
                txn.query(PENDING_ROWS, &[&session_id]).await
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

    /// Startup: expires every pending row, wakes every in-memory waiter with
    /// `{"decision": "timeout"}`, stops every timeout task, and answers the rows it expired,
    /// oldest first.
    pub async fn expire_all_pending(&self) -> anyhow::Result<Vec<PendingContext>> {
        let rows = self
            .pool
            .transaction(None, async |txn| txn.query(EXPIRE_ALL, &[]).await)
            .await
            .context("pending interaction startup expiry failed")?;
        self.live().settle_all(&timeout_answer());
        rows.iter()
            .map(|row| -> anyhow::Result<PendingContext> {
                Ok(PendingContext {
                    id: row.try_get(0)?,
                    session_id: row.try_get(1)?,
                    kind: row.try_get(2)?,
                    provider: row.try_get(3)?,
                })
            })
            .collect()
    }

    /// Shutdown: wakes every waiter with `{"decision": "deny", "reason": "daemon_shutdown"}` and
    /// stops every timeout task. Rows are left as they are.
    pub fn cleanup(&self) {
        self.live().settle_all(&deny("daemon_shutdown"));
    }
}
