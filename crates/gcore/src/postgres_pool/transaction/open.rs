//! One guarded transaction on a connection its caller holds: `BEGIN`, the write fence's
//! prelude, the body, and the settled `COMMIT` or `ROLLBACK`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::time::Instant;
use tokio_postgres::IsolationLevel;
use tokio_postgres::error::DbError;

use super::super::fence::{Binding, in_turn};
use super::super::{DedicatedSession, Pool};
use super::{
    Callback, Finalization, IN_TRANSACTION_CALLBACK, LockTarget, Transaction, TransactionError,
    is_definite_commit_rejection,
};
use crate::write_fence::{StaleAuthority, WriteFence};

/// What a guarded transaction runs under, apart from its connection and its body.
pub(super) struct Terms<'a, E> {
    pub(super) local: Option<&'a str>,
    pub(super) deadline: Option<Instant>,
    /// `deadline` again when it is the limit of the capture in force.
    pub(super) limit: Option<Instant>,
    pub(super) finalization: Option<Finalization<E>>,
    pub(super) fence: Option<Arc<WriteFence>>,
    pub(super) lock: Option<&'a dyn LockTarget>,
}

impl Pool {
    /// [`Self::fenced_transaction`] on a session the caller already holds, for writes made
    /// under one of its session-level locks. `session` comes from this pool. No connection is
    /// checked out, and the session keeps its locks whether the transaction commits or rolls
    /// back.
    ///
    /// After [`TransactionError::IndeterminateCommit`] the session's state is unknown: drop it.
    pub async fn fenced_transaction_on<T, E, F>(
        &self,
        session: &mut DedicatedSession,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.fenced_transaction_on_with_deadline(session, None, f)
            .await
    }

    /// Run a fenced transaction on an existing dedicated session with an absolute deadline.
    pub async fn fenced_transaction_on_until<T, E, F>(
        &self,
        session: &mut DedicatedSession,
        deadline: Instant,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        self.fenced_transaction_on_with_deadline(session, Some(deadline), f)
            .await
    }

    async fn fenced_transaction_on_with_deadline<T, E, F>(
        &self,
        session: &mut DedicatedSession,
        deadline: Option<Instant>,
        f: F,
    ) -> Result<T, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        let fence = self.bound_fence(true)?;
        let (turn, deadline) = self.turn(deadline)?;
        let limit = turn.deadline();
        let terms = Terms {
            local: None,
            deadline,
            limit,
            finalization: None,
            fence,
            lock: None,
        };
        let mut value = None;
        // A dedicated session never goes back to the pool, so it has no checkout to disarm.
        let mut unsettled = true;
        let callbacks = self
            .run_open(session.client_mut(), &mut unsettled, &mut value, terms, f)
            .await?;
        drop(turn);
        run_callbacks(callbacks);
        Ok(value.expect("committed callback result"))
    }

    /// The fence the next guarded transaction runs under, or its refusal.
    pub(super) fn bound_fence(
        &self,
        required: bool,
    ) -> Result<Option<Arc<WriteFence>>, TransactionError> {
        match self.binding() {
            Binding::Dormant if required => Err(TransactionError::Unfenced),
            Binding::Dormant => Ok(None),
            Binding::Armed(fence) if !fence.is_lost() => Ok(Some(fence)),
            Binding::Armed(_) | Binding::Revoked => {
                self.note_refused();
                Err(StaleAuthority::revoked().into())
            }
        }
    }

    /// The one path every guarded transaction takes once it has a connection. `unsettled` is
    /// cleared when `COMMIT` or `ROLLBACK` settles the connection's transaction state. `value`
    /// belongs to the caller, so it outlives a checkout discarded on an ambiguous `COMMIT`.
    pub(super) async fn run_open<T, E, F>(
        &self,
        object: &mut deadpool_postgres::Client,
        unsettled: &mut bool,
        value: &mut Option<T>,
        terms: Terms<'_, E>,
        f: F,
    ) -> Result<Vec<Callback>, E>
    where
        F: AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
        E: From<TransactionError>,
    {
        let Terms {
            local,
            deadline,
            limit,
            finalization,
            fence,
            lock,
        } = terms;
        let finalization_deadline = finalization.as_ref().and(deadline);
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
            statement_deadline: finalization_deadline.or(limit),
            limited: limit.is_some(),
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
            let body = in_turn(limit, f(&mut transaction));
            match IN_TRANSACTION_CALLBACK.scope((), body).await {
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
                *value = Some(ready);
                match finalization_deadline {
                    Some(cutoff) => {
                        let commit = async {
                            if Instant::now() >= cutoff {
                                return Err(TransactionError::DeadlinePassed);
                            }
                            let result = pending.take().expect("first COMMIT poll").commit().await;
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
                    None if statement_deadline.is_some_and(|cutoff| Instant::now() >= cutoff) => {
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
                    *unsettled = false;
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
                *unsettled = false;
                return Err(TransactionError::Server(error).into());
            }
            return Err(TransactionError::IndeterminateCommit(error).into());
        }
        *unsettled = false;
        Ok(callbacks
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner))
    }
}

pub(super) fn run_callbacks(callbacks: Vec<Callback>) {
    for callback in callbacks {
        let _ = callback();
    }
}
