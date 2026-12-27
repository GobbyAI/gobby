//! Start-time reconciliation of worktree rows left in the deleting state.

use crate::deletion::{self, Outcome};
use gobby_core::{
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, Pool, TransactionError},
    write_fence::StaleAuthority,
};
use std::fmt;
use uuid::Uuid;

/// Counts for one recovery pass, including refusals that retain deleting rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub attempted: usize,
    pub completed: usize,
    pub refused: usize,
    pub failed: usize,
}

/// A re-reserved worktree and the authority that captured it at startup.
#[derive(Clone)]
pub struct RecoveryReservation {
    pub(crate) id: Uuid,
    pub(crate) version: String,
    pub(crate) authority: FenceCapture,
}

impl fmt::Debug for RecoveryReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryReservation")
            .field("id", &self.id)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl RecoveryReservation {
    /// Called under the host removal lock. Pin the exact row through the Git effect,
    /// checking the captured authority after the row wait without taking a deployment lock.
    pub async fn with_current_row<T>(
        &self,
        pool: &Pool,
        effect: impl FnOnce() -> T,
    ) -> Result<Option<T>, TransactionError> {
        self.authority
            .clone()
            .scope(async {
                if FenceCapture::current_for(pool).is_none() {
                    return Err(TransactionError::Unfenced);
                }
                let mut conn = pool.get().await?;
                let tx = conn.transaction().await?;
                tx.batch_execute(
                    "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '5s'",
                )
                .await?;
                let row = tx
                    .query_opt(
                        "SELECT 1 FROM worktrees WHERE id=$1 AND status='deleting'
                         AND xmin::text=$2 FOR UPDATE",
                        &[&self.id, &self.version],
                    )
                    .await?;
                if row.is_none() {
                    return Ok(None);
                }
                match pool.check_external_authority(&tx).await {
                    // A dormant pool has no deployment epoch. The local check below
                    // still requires its original binding to be current.
                    Ok(()) | Err(TransactionError::Unfenced) => (),
                    Err(error) => return Err(error),
                }
                require_current(&self.authority)?;
                // This transaction has made no writes. Dropping it releases the row lock.
                let outcome = effect();
                drop(tx);
                Ok(Some(outcome))
            })
            .await
    }
}

pub(crate) fn require_current(authority: &FenceCapture) -> Result<(), TransactionError> {
    if authority.is_current() {
        return Ok(());
    }
    authority.note_refused();
    Err(StaleAuthority::revoked().into())
}

/// Reconcile only this machine's deleting worktrees, without forcing removal.
pub async fn recover_deleting(context: &FamilyContext) -> RecoveryReport {
    match RecoveryBatch::capture(context).await {
        Ok(Some(batch)) => batch.run(context).await,
        Ok(None) => RecoveryReport::default(),
        Err(_) => RecoveryReport {
            failed: 1,
            ..RecoveryReport::default()
        },
    }
}

/// A startup sweep can only act on the exact rows seen before readiness.
pub(crate) struct RecoveryBatch {
    authority: FenceCapture,
    rows: Vec<(Uuid, String)>,
}

impl RecoveryBatch {
    pub(crate) fn awaits_first_lease(&self, context: &FamilyContext) -> bool {
        context.lease_state().is_some()
            && context
                .serve_pool()
                .is_some_and(|pool| !self.authority.is_armed_for(&pool))
    }

    /// The managed serve pool starts revoked. Attach the process's initial snapshot
    /// to the first lease before scheduling the delayed effect.
    pub(crate) fn admit(mut self, context: &FamilyContext) -> Option<Self> {
        let pool = context.serve_pool()?;
        let authority = pool.capture_fence();
        if !authority.is_armed_for(&pool) {
            return None;
        }
        self.authority = authority;
        Some(self)
    }

    pub(crate) async fn capture(context: &FamilyContext) -> Result<Option<Self>, TransactionError> {
        let Some(pool) = context.serve_pool() else {
            return Ok(None);
        };
        let Some(machine) = read_machine_id_from_home(context.home())
            .ok()
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            return Ok(None);
        };
        let authority = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        let conn = pool.get().await?;
        let rows = conn
            .query(
                "SELECT id, xmin::text FROM worktrees WHERE machine_id=$1 AND status='deleting'
                 ORDER BY created_at DESC, id",
                &[&machine],
            )
            .await?
            .into_iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, tokio_postgres::Error>>()?;
        Ok(Some(Self { authority, rows }))
    }

    pub(crate) async fn run(self, context: &FamilyContext) -> RecoveryReport {
        let Self { authority, rows } = self;
        authority
            .clone()
            .scope(async {
                let mut report = RecoveryReport::default();
                for (id, version) in rows {
                    report.attempted += 1;
                    match deletion::recover(context, id, &version, &authority).await {
                        Ok(Outcome::Removed { .. } | Outcome::Missing) => report.completed += 1,
                        Ok(Outcome::Refused(_)) => report.refused += 1,
                        Ok(Outcome::Incomplete(_)) | Err(_) => report.failed += 1,
                    }
                }
                report
            })
            .await
    }
}
