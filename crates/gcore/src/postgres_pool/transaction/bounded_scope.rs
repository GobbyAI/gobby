//! Queries inside a transaction that end by a deadline of their own.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::OnceCell;
use tokio::time::{Instant, timeout_at};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::{LOCK_BOUND, STATEMENT_BOUNDS, Transaction, TransactionError, bounds_until};

const SAVE: &str = "SELECT
     (extract(epoch FROM current_setting('lock_timeout')::interval) * 1000)::bigint,
     (extract(epoch FROM current_setting('statement_timeout')::interval) * 1000)::bigint";
const RESTORE: &str =
    "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)";

/// A failed [`BoundedScope::query_opt`], with where it failed when that is known. It reads as
/// its [`TransactionError`] does.
#[derive(Debug)]
pub struct BoundedError {
    /// Where the query failed: `None` for a failure anywhere else, such as a setter's.
    pub origin: Option<Origin>,
    pub error: TransactionError,
}

/// Where a [`BoundedScope::query_opt`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The scope's deadline was spent at this check, so nothing more was sent.
    Refused(Refusal),
    /// The server failed a statement after its setter had armed these bounds.
    Armed(Armed),
}

/// The deadline checks of a [`BoundedScope::query_opt`], in the order it makes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Before the query sends anything.
    Entry,
    /// During the read of the timeouts in force, or after its answer.
    Save,
    /// After the bounds and `Parse`.
    Prepare,
}

/// The bounds a setter armed for the statement the server then failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Armed {
    pub stage: Stage,
    /// Whether `lock_timeout` came from the scope's deadline, not a stricter saved timeout.
    pub lock_from_cap: bool,
    /// Whether `statement_timeout` came from the scope's deadline, not a stricter saved timeout.
    pub statement_from_cap: bool,
}

/// The statement a setter armed bounds for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The `Parse` of a statement missing from the cache.
    Prepare,
    /// The statement itself.
    Execute,
}

impl From<TransactionError> for BoundedError {
    fn from(error: TransactionError) -> Self {
        Self {
            origin: None,
            error,
        }
    }
}

/// Drops the origin, for a caller that only needs the error.
impl From<BoundedError> for TransactionError {
    fn from(bounded: BoundedError) -> Self {
        bounded.error
    }
}

impl std::fmt::Display for BoundedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for BoundedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

fn at(origin: Origin) -> impl FnOnce(TransactionError) -> BoundedError {
    move |error| BoundedError {
        origin: Some(origin),
        error,
    }
}

/// The queries [`Transaction::bounded_scope`] lends its body, each ending by one deadline.
pub struct BoundedScope<'a, 'c> {
    txn: &'a Transaction<'c>,
    deadline: Instant,
    /// `lock_timeout` and `statement_timeout` before the first query, in ms; 0 is unlimited.
    saved: OnceCell<[i64; 2]>,
    /// Set while a query is unresolved, and for good once one has failed.
    failed: AtomicBool,
}

impl BoundedScope<'_, '_> {
    /// Query for at most one row, one query at a time. A spent deadline refuses before anything
    /// is sent. After a query that failed, was refused or was cancelled, the transaction can
    /// only roll back.
    pub async fn query_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, BoundedError> {
        // From the first query on, only the restore clears the transaction's own flag.
        let aborted = self.txn.failed.swap(true, Ordering::Relaxed);
        if self.failed.swap(true, Ordering::Relaxed) || (aborted && !self.saved.initialized()) {
            return Err(TransactionError::Aborted.into());
        }
        bounds_until(self.deadline, STATEMENT_BOUNDS)
            .map_err(at(Origin::Refused(Refusal::Entry)))?;
        let saved = *self.saved.get_or_try_init(|| self.save()).await?;
        // `Transaction::bounded`'s two stages, each also under any stricter saved timeout.
        let (bounds, armed) = self
            .bounds(saved, Stage::Prepare)
            .map_err(at(Origin::Refused(Refusal::Save)))?;
        let (bounded, prepared) = self.txn.prepare_staged(&bounds, statement).await;
        bounded?;
        let prepared = prepared.map_err(at(Origin::Armed(armed)))?;
        #[cfg(feature = "bounded-scope-park")]
        super::park::at(super::park::Phase::Prepare).await;
        let (bounds, armed) = self
            .bounds(saved, Stage::Execute)
            .map_err(at(Origin::Refused(Refusal::Prepare)))?;
        let (bounded, row) = tokio::join!(
            self.txn.inner.batch_execute(&bounds),
            self.txn.inner.query_opt(&prepared, params),
        );
        bounded.map_err(TransactionError::from)?;
        let row = row
            .map_err(TransactionError::from)
            .map_err(at(Origin::Armed(armed)))?;
        self.failed.store(false, Ordering::Relaxed);
        Ok(row)
    }

    /// Not through [`Transaction::query_one`], which sets both timeouts before it reads them.
    /// The client ends the wait instead, since any server bound would replace what is read.
    async fn save(&self) -> Result<[i64; 2], BoundedError> {
        let row = timeout_at(self.deadline, self.txn.inner.query_one(SAVE, &[]))
            .await
            .map_err(|_| TransactionError::DeadlinePassed)
            .map_err(at(Origin::Refused(Refusal::Save)))?
            .map_err(TransactionError::from)?;
        #[cfg(feature = "bounded-scope-park")]
        super::park::at(super::park::Phase::Save).await;
        Ok([0, 1].map(|column| row.get(column)))
    }

    /// Not through [`Transaction::query_one`] either: the last query's timeouts bound this on
    /// the server, and the transaction's own deadline ends the wait on the client.
    async fn restore(&self, saved: [i64; 2]) -> Result<(), TransactionError> {
        let [lock, statement] = saved.map(|millis| millis.to_string());
        let params: [&(dyn ToSql + Sync); 2] = [&lock, &statement];
        let restore = self.txn.inner.query_one(RESTORE, &params);
        match self.txn.statement_deadline {
            Some(deadline) => timeout_at(deadline, restore)
                .await
                .map_err(|_| TransactionError::DeadlinePassed)??,
            None => restore.await?,
        };
        Ok(())
    }

    /// The setter for `stage`, and the bounds it arms.
    fn bounds(&self, saved: [i64; 2], stage: Stage) -> Result<(String, Armed), TransactionError> {
        let [lock, statement] = saved.map(|millis| match u64::try_from(millis) {
            Ok(millis @ 1..) => (Instant::now() + Duration::from_millis(millis)).min(self.deadline),
            _ => self.deadline,
        });
        let setter = bounds_until(lock, LOCK_BOUND)? + "; ";
        let armed = Armed {
            stage,
            lock_from_cap: lock == self.deadline,
            statement_from_cap: statement == self.deadline,
        };
        Ok((
            setter + &bounds_until(statement, &["statement_timeout"])?,
            armed,
        ))
    }
}

impl Transaction<'_> {
    /// Lends `body` queries that each end on the server by `deadline`, or sooner under this
    /// transaction's own deadline or a timeout already set. Both timeouts are read once, before
    /// the first query, and put back once after `body`.
    ///
    /// From the first query until they are back the transaction can only roll back, so an error
    /// or a scope dropped in between never lets its caller commit.
    pub async fn bounded_scope<T, E, F>(&self, deadline: Instant, body: F) -> Result<T, E>
    where
        F: AsyncFnOnce(&BoundedScope<'_, '_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        let own = self.statement_deadline.unwrap_or(deadline);
        let scope = BoundedScope {
            txn: self,
            deadline: deadline.min(own),
            saved: OnceCell::new(),
            failed: AtomicBool::default(),
        };
        let value = body(&scope).await?;
        if let Some(saved) = scope.saved.get() {
            if scope.failed.load(Ordering::Relaxed) {
                return Err(TransactionError::Aborted.into());
            }
            scope.restore(*saved).await?;
            self.failed.store(false, Ordering::Relaxed);
        }
        Ok(value)
    }
}
