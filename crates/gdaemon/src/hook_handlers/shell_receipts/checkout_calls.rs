//! The lock of one checkout and the search for the calls in flight there, as shell receipts and
//! edit hooks both use them. Take the checkout lock first, then search, then lock the sessions
//! found: a call that registers in between is then never missed.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::write_fence::StaleAuthority;
use gobby_sessions::hook_rows::HookMutationScope;
use rand::Rng as _;
use serde_json::Value;
use uuid::Uuid;

use super::store::current;

/// A checkout write must restart before it mutates any rows.
#[derive(Debug)]
pub(crate) enum CheckoutRetry {
    Held,
    PeersChanged,
}

impl fmt::Display for CheckoutRetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Held => "another call holds the checkout lock",
            Self::PeersChanged => "the sessions with overlapping edit calls changed",
        })
    }
}

impl std::error::Error for CheckoutRetry {}

/// The tries of one write that takes checkouts with [`lock_checkout`]. A waiter keeps no lock and
/// no pool connection between tries. `deadline` bounds the tries and the write, and every try uses
/// the write fence captured before the first.
pub(crate) struct CheckoutTries<'a> {
    pool: &'a Pool,
    deadline: Option<Instant>,
    capture: FenceCapture,
}

impl<'a> CheckoutTries<'a> {
    pub(crate) fn new(pool: &'a Pool, deadline: Option<Instant>) -> Self {
        Self {
            pool,
            deadline,
            capture: FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence()),
        }
    }

    /// Runs `work`, which locks its checkouts before any write, in a new transaction. `None` means
    /// a retryable lock conflict rolled back the transaction and the retry pause is over.
    pub(crate) async fn run<T>(
        &self,
        work: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let capture = self.capture.clone();
        let tried = match self.deadline {
            Some(deadline) => {
                let write = self.pool.transaction_until(deadline.into(), None, work);
                capture.scope(write).await
            }
            None => capture.scope(self.pool.transaction(None, work)).await,
        };
        match tried {
            Err(error) if error.is::<CheckoutRetry>() => {}
            done => return done.map(Some),
        }
        if self.capture.is_armed_for(self.pool)
            && !self.pool.capture_fence().is_armed_for(self.pool)
        {
            return Err(TransactionError::from(StaleAuthority::revoked()).into());
        }
        // Random, so that waiters which started together do not keep colliding.
        let pause = Duration::from_millis(rand::thread_rng().gen_range(20..60));
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() + pause >= deadline)
        {
            return Err(TransactionError::DeadlinePassed.into());
        }
        tokio::time::sleep(pause).await;
        Ok(None)
    }
}

/// Serializes the native begin and end of calls in this checkout across sessions, until `txn`
/// ends. A caller with several checkouts locks them in path order. A held lock is an error that
/// ends the try of [`CheckoutTries::run`].
pub(crate) async fn lock_checkout(
    txn: &Transaction<'_>,
    scope: HookMutationScope,
    root: &str,
) -> anyhow::Result<()> {
    let key = format!(
        "hook-shell:{}:{}:{root}",
        scope.machine_id, scope.project_id
    );
    let locked: bool = txn
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?
        .get(0);
    if locked {
        Ok(())
    } else {
        Err(CheckoutRetry::Held.into())
    }
}

/// The other sessions with a current call in this checkout, and those calls' ids. A session's
/// status is no filter: a background call can outlive its session.
pub(crate) async fn overlaps(
    txn: &Transaction<'_>,
    scope: HookMutationScope,
    session: Uuid,
    root: &str,
    now: f64,
) -> anyhow::Result<BTreeMap<Uuid, Vec<String>>> {
    let rows = txn
        .query(
            "SELECT vars.session_id, calls.key, calls.value
             FROM session_variables AS vars
             JOIN sessions AS sess ON sess.id = vars.session_id
             CROSS JOIN LATERAL jsonb_each(
                CASE WHEN jsonb_typeof(vars.variables -> 'worktree_shell_calls') = 'object'
                     THEN vars.variables -> 'worktree_shell_calls' ELSE '{}'::jsonb END
             ) AS calls
             WHERE sess.machine_id = $1 AND sess.project_id = $2
               AND sess.id <> $3 AND calls.value ->> 'root' = $4
             ORDER BY vars.session_id, calls.key",
            &[&scope.machine_id, &scope.project_id, &session, &root],
        )
        .await?;
    let mut peers = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        if current(&row.try_get::<_, Value>(2)?, now) {
            peers
                .entry(row.try_get(0)?)
                .or_default()
                .push(row.try_get(1)?);
        }
    }
    Ok(peers)
}
