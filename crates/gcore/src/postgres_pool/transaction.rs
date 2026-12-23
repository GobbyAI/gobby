//! The transaction boundary: one checkout, its commit outcome, and the
//! advisory locks and after-commit callbacks that belong to it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tokio_postgres::error::{DbError, Severity, SqlState};
use tokio_postgres::types::ToSql;
use tokio_postgres::{IsolationLevel, Row, Statement};

use super::fence::Binding;
use super::row::RowError;
use super::{Pool, PoolError};
use crate::write_fence::{self, StaleAuthority, WriteFence};

mod bounded_scope;
#[cfg(feature = "bounded-scope-park")]
pub mod park;

pub use bounded_scope::{Armed, BoundedError, BoundedScope, Origin, Refusal, Stage};

/// A synchronous after-commit callback. One that needs database work signals
/// an async task (a channel send or `Notify`) instead of blocking a worker.
type Callback = Box<dyn FnOnce() -> anyhow::Result<()> + Send>;

struct Finalization<E> {
    cleanup: Duration,
    rollback_unconfirmed: fn(E) -> E,
}

const SAVEPOINT_NAME: &str = "gobby_scoped_savepoint";
const LOCK_BOUND: &[&str] = &["lock_timeout"];
const STATEMENT_BOUNDS: &[&str] = &["lock_timeout", "statement_timeout"];
const ADVISORY_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtext($1))";
// Once a write is rejected, give ROLLBACK one bounded round trip to reuse the checkout.
const ROLLBACK_CLEANUP: Duration = Duration::from_secs(1);

/// The simple query that sets each of `settings`, for the rest of the transaction, to the time
/// left until `deadline`: at least 1ms, since 0 turns a timeout off. The value is a computed
/// integer of milliseconds, never caller text. A simple-query `SET` needs no Parse and takes no
/// relation lock, so pipelined ahead of a prepare it bounds that Parse's own lock wait. A spent
/// deadline refuses.
fn bounds_until(deadline: Instant, settings: &[&str]) -> Result<String, TransactionError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(TransactionError::DeadlinePassed);
    }
    let millis = left.as_millis().max(1);
    let sets: Vec<String> = settings
        .iter()
        .map(|setting| format!("SET LOCAL {setting} = '{millis}ms'"))
        .collect();
    Ok(sets.join("; "))
}

tokio::task_local! {
    static IN_TRANSACTION_CALLBACK: ();
}

/// An advisory lock a transaction holds until it ends. Family crates define
/// their own; the keys are the Python daemon's strings (for example
/// `task_lifecycle:{task_id}`), so both daemons contend on the same locks.
pub trait LockTarget: Sync {
    /// Nested acquisitions in one transaction must strictly increase this.
    fn priority(&self) -> i32;
    /// Locked in order, each with `pg_advisory_xact_lock(hashtext(key))`.
    fn keys(&self) -> Vec<String>;
    /// True for a target that, once held, covers each later one-key target of its priority
    /// whose key it holds, as Python's `SessionVariableTransfer` covers a
    /// `SessionVariableMutation`. Such a target never equals one that is not, even when
    /// their keys match.
    fn covers_member_keys(&self) -> bool {
        false
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransactionError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("PostgreSQL statement failed")]
    Server(#[from] tokio_postgres::Error),
    #[error("the PostgreSQL COMMIT outcome was not observed")]
    IndeterminateCommit(#[source] tokio_postgres::Error),
    #[error("the PostgreSQL COMMIT acknowledgement missed its deadline")]
    IndeterminateCommitTimeout,
    #[error("PostgreSQL did not acknowledge ROLLBACK")]
    RollbackUnconfirmed(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("a statement failed inside the transaction, so it was rolled back")]
    Aborted,
    #[error("after-commit callbacks are not supported in read-only snapshots")]
    SnapshotCallbackRegistered,
    #[error("nested lock priority must increase: {held} -> {requested}")]
    LockOrder { held: i32, requested: i32 },
    #[error("a lock target named no keys")]
    EmptyLockTarget,
    #[error(transparent)]
    Row(#[from] RowError),
    /// The write fence refused: the lease authority this transaction was bound to is no longer
    /// the hub's. Never a pool outage; retrying under the same authority cannot succeed.
    #[error(transparent)]
    Stale(#[from] StaleAuthority),
    /// A transaction that requires the write fence was bound to a pool that was never armed.
    /// The wiring is missing; no authority was revoked.
    #[error("the transaction requires the write fence, and its pool was never armed")]
    Unfenced,
    /// A deadline-bound transaction found its deadline spent at a checkout, `BEGIN`, lock,
    /// statement or `COMMIT`, so it sent nothing more there and rolled back.
    #[error("the transaction's deadline passed")]
    DeadlinePassed,
}

/// One open transaction, lent to the `Pool::transaction` closure.
pub struct Transaction<'c> {
    inner: deadpool_postgres::Transaction<'c>,
    /// Set when a statement fails. PostgreSQL has then aborted the
    /// transaction, and only a scoped child can recover its own failure, so a closure
    /// that swallows the error and returns `Ok` gets `Aborted` instead.
    failed: AtomicBool,
    /// `(priority, keys, covers_member_keys)` of each lock target held, outermost first.
    locks: Mutex<Vec<(i32, Vec<String>, bool)>>,
    callbacks: Mutex<Vec<Callback>>,
    /// Set inside [`Pool::transaction_until`]'s closure: each statement, lock and the `COMMIT`
    /// first refuse once it is spent, and each statement is sent with the time left as its
    /// `lock_timeout` and `statement_timeout`.
    statement_deadline: Option<Instant>,
}

/// A nested SQL scope inside a checked pool transaction.
pub struct Savepoint<'c> {
    inner: deadpool_postgres::Transaction<'c>,
    failed: AtomicBool,
    fatal: AtomicBool,
}

impl Savepoint<'_> {
    /// Query for rows inside the savepoint.
    pub async fn query(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, TransactionError> {
        self.record(self.inner.query(statement, params).await)
    }

    /// Query for at most one row inside the savepoint.
    pub async fn query_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, TransactionError> {
        self.record(self.inner.query_opt(statement, params).await)
    }

    /// Execute a statement inside the savepoint.
    pub async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, TransactionError> {
        self.record(self.inner.execute(statement, params).await)
    }

    fn record<T>(&self, result: Result<T, tokio_postgres::Error>) -> Result<T, TransactionError> {
        result.map_err(|error| {
            self.failed.store(true, Ordering::Relaxed);
            if error.as_db_error().is_none_or(|detail| {
                let code = detail.code().code();
                code.starts_with("08")
                    || code.starts_with("40")
                    || matches!(
                        detail.parsed_severity(),
                        Some(Severity::Fatal | Severity::Panic)
                    )
            }) {
                self.fatal.store(true, Ordering::Relaxed);
            }
            TransactionError::Server(error)
        })
    }
}

impl Transaction<'_> {
    /// Run an isolated SQL attempt. An inner error means the attempt was
    /// rolled back and the caller may continue. An outer error aborts the batch.
    pub async fn with_savepoint<T, E, F>(
        &mut self,
        body: F,
    ) -> Result<Result<T, E>, TransactionError>
    where
        F: AsyncFnOnce(&Savepoint<'_>) -> Result<T, E>,
    {
        if self.failed.swap(true, Ordering::Relaxed) {
            return Err(TransactionError::Aborted);
        }
        // Until release or recovery finishes, cancellation must poison the parent.
        let (outcome, failed, fatal, rolled_back) = {
            let child = Savepoint {
                inner: self.inner.savepoint(SAVEPOINT_NAME).await?,
                failed: AtomicBool::default(),
                fatal: AtomicBool::default(),
            };
            let outcome = body(&child).await;
            let failed = child.failed.into_inner();
            let fatal = child.fatal.into_inner();
            let rolled_back = outcome.is_err() || failed;
            if rolled_back {
                child.inner.rollback().await?;
            } else {
                child.inner.commit().await?;
            }
            (outcome, failed, fatal, rolled_back)
        };
        if rolled_back {
            // ROLLBACK TO keeps the PostgreSQL savepoint on the stack.
            self.inner
                .batch_execute(&format!("RELEASE SAVEPOINT {SAVEPOINT_NAME}"))
                .await?;
        }
        if fatal || (failed && outcome.is_ok()) {
            return Err(TransactionError::Aborted);
        }
        self.failed.store(false, Ordering::Relaxed);
        Ok(outcome)
    }

    pub async fn query(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, TransactionError> {
        match self.statement_deadline {
            None => self.record(self.inner.query(statement, params).await),
            Some(deadline) => {
                self.bounded(deadline, statement, async |prepared| {
                    self.inner.query(prepared, params).await
                })
                .await
            }
        }
    }

    pub async fn query_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, TransactionError> {
        match self.statement_deadline {
            None => self.record(self.inner.query_opt(statement, params).await),
            Some(deadline) => {
                self.bounded(deadline, statement, async |prepared| {
                    self.inner.query_opt(prepared, params).await
                })
                .await
            }
        }
    }

    pub async fn query_one(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, TransactionError> {
        match self.statement_deadline {
            None => self.record(self.inner.query_one(statement, params).await),
            Some(deadline) => {
                self.bounded(deadline, statement, async |prepared| {
                    self.inner.query_one(prepared, params).await
                })
                .await
            }
        }
    }

    pub async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, TransactionError> {
        match self.statement_deadline {
            None => self.record(self.inner.execute(statement, params).await),
            Some(deadline) => {
                self.bounded(deadline, statement, async |prepared| {
                    self.inner.execute(prepared, params).await
                })
                .await
            }
        }
    }

    /// `statement` run by `run`, with the time left until `deadline` as its `lock_timeout` and
    /// `statement_timeout` in both of its stages. The bounds are pipelined ahead of the prepare,
    /// so a cache miss's Parse, which can wait on a relation lock, ends on the server by the
    /// deadline. They are then measured again and pipelined right ahead of the statement, so
    /// nothing awaited stands between them. A spent deadline refuses with
    /// [`TransactionError::DeadlinePassed`] before either stage sends anything.
    async fn bounded<T>(
        &self,
        deadline: Instant,
        statement: &str,
        run: impl AsyncFnOnce(&Statement) -> Result<T, tokio_postgres::Error>,
    ) -> Result<T, TransactionError> {
        let bounds = bounds_until(deadline, STATEMENT_BOUNDS)?;
        let prepared = self.prepare_bounded(&bounds, statement).await?;
        let bounds = bounds_until(deadline, STATEMENT_BOUNDS)?;
        let (bounded, outcome) = tokio::join!(self.inner.batch_execute(&bounds), run(&prepared));
        let bounded = self.record(bounded);
        let outcome = self.record(outcome);
        bounded?;
        outcome
    }

    /// `statement` prepared with `bounds` pipelined ahead of it, so the server bounds the Parse
    /// a cache miss sends. A cache hit sends the bounds alone.
    async fn prepare_bounded(
        &self,
        bounds: &str,
        statement: &str,
    ) -> Result<Statement, TransactionError> {
        let (bounded, prepared) = self.prepare_staged(bounds, statement).await;
        bounded?;
        prepared
    }

    /// [`Self::prepare_bounded`]'s two results apart: the bounds' setter, then the statement.
    async fn prepare_staged(
        &self,
        bounds: &str,
        statement: &str,
    ) -> (
        Result<(), TransactionError>,
        Result<Statement, TransactionError>,
    ) {
        let (bounded, prepared) = tokio::join!(
            self.inner.batch_execute(bounds),
            self.inner.prepare_cached(statement),
        );
        (self.record(bounded), self.record(prepared))
    }

    async fn batch(&self, statements: &str) -> Result<(), TransactionError> {
        self.record(self.inner.batch_execute(statements).await)
    }

    /// The write fence's two commands, pipelined in order on this transaction: the shared lock,
    /// then the epoch read, a separate statement whose snapshot is taken after the grant. Both
    /// results are drained and checked before the caller's SQL; a refusal leaves the
    /// transaction to roll back, which releases the lock.
    ///
    /// Under a `deadline` a `lock_timeout` of the time left leads the prepares, so the epoch
    /// read's Parse, which locks its table, ends on the server by the deadline. It is measured
    /// again once both are prepared and leads the pipeline, so nothing awaited stands between it
    /// and the lock.
    async fn run_prelude(
        &self,
        fence: &WriteFence,
        deadline: Option<Instant>,
    ) -> Result<(), TransactionError> {
        let prelude = write_fence::prelude();
        let (lock, epoch) = match deadline {
            None => (
                self.record(self.inner.prepare_cached(&prelude.lock).await)?,
                self.record(self.inner.prepare_cached(&prelude.epoch).await)?,
            ),
            Some(deadline) => {
                let bound = bounds_until(deadline, LOCK_BOUND)?;
                let (bounded, lock, epoch) = tokio::join!(
                    self.inner.batch_execute(&bound),
                    self.inner.prepare_cached(&prelude.lock),
                    self.inner.prepare_cached(&prelude.epoch),
                );
                let bounded = self.record(bounded);
                let lock = self.record(lock);
                let epoch = self.record(epoch);
                bounded?;
                (lock?, epoch?)
            }
        };
        let bound = deadline.map(|deadline| bounds_until(deadline, LOCK_BOUND));
        let bound = bound.transpose()?;
        let key: [&(dyn ToSql + Sync); 1] = [&fence.key()];
        let token: [&(dyn ToSql + Sync); 1] = [&fence.token()];
        let (bounded, locked, read) = tokio::join!(
            self.set_bounds(bound.as_deref()),
            self.inner.query_one(&lock, &key),
            self.inner.query_opt(&epoch, &token),
        );
        let bounded = self.record(bounded);
        let locked = self.record(locked);
        let read = self.record(read);
        bounded?;
        locked?;
        let found = read?.map(|row| row.try_get::<_, i64>(0)).transpose();
        fence.check(self.record(found)?)?;
        Ok(())
    }

    /// Sends `bounds` when there are any; a simple query sent on the first poll, so it goes out
    /// ahead of whatever is joined after it.
    async fn set_bounds(&self, bounds: Option<&str>) -> Result<(), tokio_postgres::Error> {
        match bounds {
            Some(bounds) => self.inner.batch_execute(bounds).await,
            None => Ok(()),
        }
    }

    /// One lock target key whose wait ends at `deadline`, in [`Self::bounded`]'s two stages:
    /// its `lock_timeout` leads the prepare, then is measured again and pipelined right ahead
    /// of the lock.
    async fn lock_key_until(&self, key: &str, deadline: Instant) -> Result<(), TransactionError> {
        let bound = bounds_until(deadline, LOCK_BOUND)?;
        let lock = self.prepare_bounded(&bound, ADVISORY_LOCK).await?;
        let bound = bounds_until(deadline, LOCK_BOUND)?;
        let params: [&(dyn ToSql + Sync); 1] = [&key];
        let (bounded, locked) = tokio::join!(
            self.inner.batch_execute(&bound),
            self.inner.execute(&lock, &params),
        );
        let bounded = self.record(bounded);
        let locked = self.record(locked);
        bounded?;
        locked?;
        Ok(())
    }

    fn record<T>(&self, result: Result<T, tokio_postgres::Error>) -> Result<T, TransactionError> {
        if result.is_err() {
            self.failed.store(true, Ordering::Relaxed);
        }
        Ok(result?)
    }

    /// Take `target`'s locks until the transaction ends. A target already
    /// held is a no-op, and so is a one-key target whose key a held covering
    /// target of its priority holds; any other must outrank every target held,
    /// and both refusals are decided before any SQL is sent.
    pub async fn acquire_lock(&self, target: &dyn LockTarget) -> Result<(), TransactionError> {
        self.acquire_lock_inner(target, self.statement_deadline)
            .await
    }

    /// [`Self::acquire_lock`] whose key waits each end at `deadline`, when there is one.
    async fn acquire_lock_inner(
        &self,
        target: &dyn LockTarget,
        deadline: Option<Instant>,
    ) -> Result<(), TransactionError> {
        let identity = (
            target.priority(),
            target.keys(),
            target.covers_member_keys(),
        );
        {
            let locks = locked(&self.locks);
            if locks.contains(&identity) {
                return Ok(());
            }
            // Python's postgres_pool.py:520-524 scans every held lock, not only the last.
            if let (priority, [key], false) = (identity.0, identity.1.as_slice(), identity.2)
                && locks
                    .iter()
                    .any(|(held, keys, covers)| *covers && *held == priority && keys.contains(key))
            {
                return Ok(());
            }
            if identity.1.is_empty() {
                return Err(TransactionError::EmptyLockTarget);
            }
            if let Some(&(held, _, _)) = locks.last()
                && identity.0 <= held
            {
                return Err(TransactionError::LockOrder {
                    held,
                    requested: identity.0,
                });
            }
        }
        for key in &identity.1 {
            match deadline {
                None => {
                    self.execute(ADVISORY_LOCK, &[key]).await?;
                }
                Some(deadline) => self.lock_key_until(key, deadline).await?,
            }
        }
        locked(&self.locks).push(identity);
        Ok(())
    }

    /// Run `callback` after a successful `COMMIT`, once the checkout is back
    /// in the pool, in registration order. Its error is discarded: it cannot
    /// change the committed result, and the remaining callbacks still run.
    pub fn after_commit(&self, callback: Callback) {
        locked(&self.callbacks).push(callback);
    }
}

/// Owns the pooled connection while a transaction is open.
struct Checkout {
    object: Option<deadpool_postgres::Client>,
    /// Set from the checkout until `COMMIT` or `ROLLBACK` settles the session's
    /// transaction state.
    armed: bool,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.armed
            && let Some(object) = self.object.take()
        {
            drop(deadpool_postgres::Object::take(object));
        }
    }
}

impl Pool {
    /// Observe a transaction callback without changing pool nesting behavior.
    pub(crate) fn in_transaction_callback() -> bool {
        IN_TRANSACTION_CALLBACK.try_with(|()| ()).is_ok()
    }

    /// Check out a connection, `BEGIN`, take `lock`, and run `f`; commit on
    /// `Ok` and run the after-commit callbacks, roll back on `Err`. An `Ok`
    /// after any statement failed rolls back too and returns `Aborted`.
    ///
    /// The two lifetimes in `f`'s argument are independent: tying them
    /// (`&'t Transaction<'t>`) fails the `Send` check of a spawned call.
    ///
    /// On an armed pool the transaction is READ COMMITTED and the write fence's prelude runs
    /// first (see [`crate::write_fence`]); a revoked pool refuses before its checkout, and a
    /// dormant pool sends nothing extra.
    pub async fn transaction<T, E, F>(&self, lock: Option<&dyn LockTarget>, f: F) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_with_local(None, lock, f).await
    }

    /// [`Pool::transaction`] for writes that must hold the write fence: a pool that was
    /// never armed refuses before its checkout too, with [`TransactionError::Unfenced`].
    pub async fn fenced_transaction<T, E, F>(
        &self,
        lock: Option<&dyn LockTarget>,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_inner(None, None, None, lock, true, async |txn| f(&*txn).await)
            .await
    }

    /// [`Self::fenced_transaction`] whose lock waits before `f`, the write fence's and
    /// `lock`'s, end by `deadline` as measured here, plus the one-way trip of the pipeline
    /// that carries each wait's bound to the server. The checkout wait and `BEGIN` end at the
    /// deadline on the client too, and the transaction is armed from its checkout, so one
    /// dropped before it settles closes its connection. The deadline is charged at each lock
    /// wait; one found spent refuses with
    /// [`TransactionError::DeadlinePassed`], sending nothing more, and the transaction rolls
    /// back. Inside `f` the last bound stays only as a per-wait limit; `f` sets its own
    /// `lock_timeout` to bound its waits by an absolute time.
    pub async fn fenced_transaction_until<T, E, F>(
        &self,
        deadline: Instant,
        lock: Option<&dyn LockTarget>,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_inner(None, Some(deadline), None, lock, true, async |txn| {
            f(&*txn).await
        })
        .await
    }

    /// [`Self::transaction`] bounded by `deadline` at each await that can wait on another
    /// session or on the server:
    /// - the checkout and `BEGIN` end at `deadline` on the client;
    /// - on an armed pool the write fence's and `lock`'s waits end by `deadline` on the server,
    ///   as in [`Self::fenced_transaction_until`];
    /// - inside `f`, each `query`, `query_opt`, `query_one`, `execute` and `acquire_lock` first
    ///   refuses once `deadline` is spent, sending nothing, and otherwise runs with the time
    ///   left as its `lock_timeout` (and, for a statement, its `statement_timeout`), so its wait
    ///   ends on the server by `deadline` plus the one-way trip;
    /// - `COMMIT` is sent only if `deadline` has not passed when it is decided; a spent one
    ///   rolls back and returns [`TransactionError::DeadlinePassed`]. A `COMMIT` sent before
    ///   `deadline` may complete after it. An unobserved outcome returns
    ///   [`TransactionError::IndeterminateCommit`], closes the connection and is not retried.
    ///
    /// Each refusal is [`TransactionError::DeadlinePassed`]. A dormant pool sends nothing extra
    /// before `f` and is not refused. Dropped before it settles, the transaction closes its
    /// connection, so the pool never lends one that is still running a statement.
    pub async fn transaction_until<T, E, F>(
        &self,
        deadline: Instant,
        lock: Option<&dyn LockTarget>,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_inner(None, Some(deadline), None, lock, false, async |txn| {
            txn.statement_deadline = Some(deadline);
            f(&*txn).await
        })
        .await
    }

    /// Run under one absolute cutoff, including the server's COMMIT acknowledgement.
    /// An armed pool always uses its write fence. `require_fence` also refuses dormant pools.
    /// ROLLBACK cleanup is capped by `write_timeout`, the original full write budget.
    pub async fn transaction_finalizing_until<T, F>(
        &self,
        deadline: Instant,
        write_timeout: Duration,
        lock: Option<&dyn LockTarget>,
        require_fence: bool,
        f: F,
    ) -> anyhow::Result<T>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<T>,
    {
        self.transaction_inner(
            None,
            Some(deadline),
            Some(Finalization {
                cleanup: ROLLBACK_CLEANUP.min(write_timeout),
                rollback_unconfirmed: |original: anyhow::Error| {
                    TransactionError::RollbackUnconfirmed(original.into()).into()
                },
            }),
            lock,
            require_fence,
            async |txn| f(&*txn).await,
        )
        .await
    }

    /// Run an observational snapshot against a consistent database view.
    /// The database enforces read-only repeatable-read mode from the outset.
    /// Nested snapshot calls are unsupported. Registering an after-commit
    /// callback refuses the snapshot and rolls it back without running it.
    pub async fn read_snapshot<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        if matches!(self.binding(), Binding::Revoked) {
            self.note_refused();
            return Err(TransactionError::from(StaleAuthority::revoked()).into());
        }
        // Armed from its checkout, as every guarded transaction is.
        let mut checkout = Checkout {
            object: None,
            armed: true,
        };
        let object = checkout
            .object
            .insert(self.get().await.map_err(TransactionError::from)?);
        let transaction = Transaction {
            inner: object
                .build_transaction()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(TransactionError::from)?,
            failed: AtomicBool::default(),
            locks: Mutex::default(),
            callbacks: Mutex::default(),
            statement_deadline: None,
        };
        // Establish the database snapshot before lending it to the callback.
        let outcome = match transaction.query_one("SELECT 1", &[]).await {
            Ok(_) => f(&transaction).await,
            Err(error) => Err(error.into()),
        };
        let outcome = if !locked(&transaction.callbacks).is_empty() {
            Err(TransactionError::SnapshotCallbackRegistered.into())
        } else if outcome.is_ok() && transaction.failed.load(Ordering::Relaxed) {
            Err(TransactionError::Aborted.into())
        } else {
            outcome
        };
        let Transaction { inner, .. } = transaction;

        let value = match outcome {
            Ok(value) => value,
            Err(error) => {
                #[cfg(test)]
                self.pause_at_rollback_gate().await;
                if inner.rollback().await.is_ok() {
                    checkout.armed = false;
                }
                return Err(error);
            }
        };
        if let Err(error) = inner.commit().await {
            let severity = error
                .as_db_error()
                .and_then(DbError::parsed_severity)
                .map(|severity| severity.to_string());
            if is_definite_commit_rejection(error.code(), severity.as_deref()) {
                checkout.armed = false;
                return Err(TransactionError::Server(error).into());
            }
            return Err(TransactionError::IndeterminateCommit(error).into());
        }
        checkout.armed = false;
        Ok(value)
    }

    /// [`Self::transaction`] with `local` (`SET LOCAL` statements) run right after `BEGIN`,
    /// ahead of the write fence's prelude, so its bounds cover the fence wait too.
    pub async fn transaction_with_local<T, E, F>(
        &self,
        local: Option<&str>,
        lock: Option<&dyn LockTarget>,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_inner(local, None, None, lock, false, async |txn| f(&*txn).await)
            .await
    }

    /// Run checked SQL with access to savepoints in the same fenced transaction.
    pub async fn transaction_with_savepoints<T, E, F>(
        &self,
        lock: Option<&dyn LockTarget>,
        body: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.transaction_inner(None, None, None, lock, false, body)
            .await
    }

    /// The one path every guarded transaction takes. The binding is read once, so the
    /// fence `fence_required` was checked against is the one the prelude runs with.
    async fn transaction_inner<T, E, F>(
        &self,
        local: Option<&str>,
        deadline: Option<Instant>,
        finalization: Option<Finalization<E>>,
        lock: Option<&dyn LockTarget>,
        fence_required: bool,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        let finalization_deadline = finalization.as_ref().and(deadline);
        // Bound before the checkout wait: work admitted under one binding keeps it.
        let fence = match self.binding() {
            Binding::Dormant if fence_required => {
                return Err(TransactionError::Unfenced.into());
            }
            Binding::Dormant => None,
            Binding::Armed(fence) => Some(fence),
            Binding::Revoked => {
                self.note_refused();
                return Err(TransactionError::from(StaleAuthority::revoked()).into());
            }
        };
        // The checkout drops at the end of this block, after everything that
        // borrows it, so the callbacks run with the connection back in the pool.
        let (value, callbacks) = {
            // A callback can return a finalization permit. On an ambiguous COMMIT,
            // discard the checkout before releasing that permit.
            let mut value = None;
            // Armed from its checkout: a caller may drop it mid-statement, and such a
            // connection must not go back. Only a settled COMMIT or ROLLBACK disarms it.
            let mut checkout = Checkout {
                object: None,
                armed: true,
            };
            let checked_out = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, self.get())
                    .await
                    .map_err(|_| TransactionError::DeadlinePassed)?,
                None => self.get().await,
            };
            let object = checkout
                .object
                .insert(checked_out.map_err(TransactionError::from)?);
            // The fence's epoch read is fresh only under READ COMMITTED, so a guarded
            // transaction opens in it whatever the connection defaults to.
            let mut opening = object.build_transaction();
            if fence.is_some() || finalization_deadline.is_some() {
                opening = opening.isolation_level(IsolationLevel::ReadCommitted);
            }
            // BEGIN holds nothing, so ending it on the client at the deadline races no server
            // bound; the armed checkout closes the connection.
            let begun = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, opening.start())
                    .await
                    .map_err(|_| TransactionError::DeadlinePassed)?,
                None => opening.start().await,
            };
            let mut transaction = Transaction {
                inner: begun.map_err(TransactionError::from)?,
                failed: AtomicBool::default(),
                locks: Mutex::default(),
                callbacks: Mutex::default(),
                statement_deadline: finalization_deadline,
            };
            let work = async {
                if let Some(local) = local {
                    transaction.batch(local).await?;
                }
                // A deadline is charged after the checkout and BEGIN, at each lock wait; a
                // spent one sends nothing more, and the rollback below ends the transaction.
                if let Some(fence) = &fence {
                    let checked = transaction.run_prelude(fence, deadline).await;
                    if matches!(checked, Err(TransactionError::Stale(_))) {
                        self.note_refused();
                    }
                    checked?;
                }
                if let Some(target) = lock {
                    transaction.acquire_lock_inner(target, deadline).await?;
                }
                match IN_TRANSACTION_CALLBACK.scope((), f(&mut transaction)).await {
                    Ok(_) if transaction.failed.load(Ordering::Relaxed) => {
                        Err(TransactionError::Aborted.into())
                    }
                    outcome => outcome,
                }
            };
            let outcome = match finalization_deadline {
                Some(cutoff) => tokio::time::timeout_at(cutoff, work)
                    .await
                    .unwrap_or_else(|_| Err(TransactionError::DeadlinePassed.into())),
                None => work.await,
            };
            let Transaction {
                inner,
                callbacks,
                statement_deadline,
                ..
            } = transaction;
            let mut pending = Some(inner);
            let committed = match outcome {
                Ok(ready) => {
                    value = Some(ready);
                    match finalization_deadline {
                        Some(cutoff) => {
                            let commit = async {
                                if Instant::now() >= cutoff {
                                    return Err(TransactionError::DeadlinePassed);
                                }
                                let result =
                                    pending.take().expect("first COMMIT poll").commit().await;
                                if Instant::now() >= cutoff {
                                    return Err(TransactionError::IndeterminateCommitTimeout);
                                }
                                Ok(result)
                            };
                            tokio::select! {
                                biased;
                                () = tokio::time::sleep_until(cutoff) => Err(if pending.is_some() {
                                    TransactionError::DeadlinePassed
                                } else {
                                    TransactionError::IndeterminateCommitTimeout
                                }),
                                result = commit => result,
                            }
                            .map_err(E::from)
                        }
                        None if statement_deadline
                            .is_some_and(|cutoff| Instant::now() >= cutoff) =>
                        {
                            Err(TransactionError::DeadlinePassed.into())
                        }
                        None => Ok(pending.take().expect("COMMIT transaction").commit().await),
                    }
                }
                Err(error) => Err(error),
            };
            let committed = match (committed, pending) {
                (Ok(committed), None) => committed,
                (Err(error), Some(inner)) => {
                    #[cfg(test)]
                    self.pause_at_rollback_gate().await;
                    let rollback = match finalization.as_ref().map(|policy| policy.cleanup) {
                        Some(cleanup) => tokio::time::timeout(cleanup, inner.rollback())
                            .await
                            .is_ok_and(|result| result.is_ok()),
                        None => inner.rollback().await.is_ok(),
                    };
                    if rollback {
                        checkout.armed = false;
                    } else if let Some(policy) = finalization {
                        return Err((policy.rollback_unconfirmed)(error));
                    }
                    return Err(error);
                }
                (Err(error), None) => return Err(error),
                (Ok(_), Some(_)) => unreachable!("COMMIT requires the pending transaction"),
            };
            if let Err(error) = committed {
                let severity = error
                    .as_db_error()
                    .and_then(DbError::parsed_severity)
                    .map(|severity| severity.to_string());
                if is_definite_commit_rejection(error.code(), severity.as_deref()) {
                    checkout.armed = false;
                    return Err(TransactionError::Server(error).into());
                }
                return Err(TransactionError::IndeterminateCommit(error).into());
            }
            checkout.armed = false;
            (value.expect("committed callback result"), callbacks)
        };
        let callbacks = callbacks
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for callback in callbacks {
            let _ = callback();
        }
        Ok(value)
    }

    /// Test seam: signal the armed rollback once, then suspend before it.
    #[cfg(test)]
    async fn pause_at_rollback_gate(&self) {
        let gate = locked(&self.rollback_gate).take();
        if let Some(gate) = gate {
            let _ = gate.send(());
            std::future::pending::<()>().await;
        }
    }
}

/// No critical section here can leave its data half-updated, so a poisoned
/// lock is still sound to use.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a failed `COMMIT` definitely rolled back: an integrity (23) or
/// transaction-rollback (40) class, or any other ERROR-severity response.
/// Cancellation, lock timeout, and statement-completion-unknown leave the
/// outcome unknown, as does a lost connection.
fn is_definite_commit_rejection(code: Option<&SqlState>, severity: Option<&str>) -> bool {
    let Some(code) = code else {
        return false;
    };
    if [
        SqlState::QUERY_CANCELED,
        SqlState::LOCK_NOT_AVAILABLE,
        SqlState::T_R_STATEMENT_COMPLETION_UNKNOWN,
    ]
    .contains(code)
    {
        return false;
    }
    code.code().starts_with("23") || code.code().starts_with("40") || severity == Some("ERROR")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_rejection_table() {
        let cases = [
            (Some(SqlState::UNIQUE_VIOLATION), Some("ERROR"), true),
            (Some(SqlState::UNIQUE_VIOLATION), Some("FATAL"), true),
            (
                Some(SqlState::T_R_SERIALIZATION_FAILURE),
                Some("ERROR"),
                true,
            ),
            (Some(SqlState::T_R_DEADLOCK_DETECTED), None, true),
            (
                Some(SqlState::T_R_STATEMENT_COMPLETION_UNKNOWN),
                Some("ERROR"),
                false,
            ),
            (Some(SqlState::QUERY_CANCELED), Some("ERROR"), false),
            (Some(SqlState::LOCK_NOT_AVAILABLE), Some("ERROR"), false),
            (Some(SqlState::DIVISION_BY_ZERO), Some("ERROR"), true),
            (Some(SqlState::ADMIN_SHUTDOWN), Some("FATAL"), false),
            (None, None, false),
        ];
        for (code, severity, definite) in cases {
            assert_eq!(
                is_definite_commit_rejection(code.as_ref(), severity),
                definite,
                "{:?} at {severity:?}",
                code.as_ref().map(SqlState::code)
            );
        }
    }
}
