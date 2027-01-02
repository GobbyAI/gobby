//! Start-time reconciliation of checkout rows left in the deleting state.

use crate::deletion::{self, Kind, Outcome};
use gobby_core::{
    family::{FamilyContext, lifecycle::HookError},
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, TransactionError},
    recovery_step::{NativeRecoveryStep, StepInput, StepOutput},
    route_family::BoxFut,
};
use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Counts for one recovery pass, including refusals that retain deleting rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub attempted: usize,
    pub completed: usize,
    pub refused: usize,
    pub failed: usize,
}

/// Reconcile only this machine's deleting checkouts, without forcing removal.
pub async fn recover_deleting(context: &FamilyContext) -> RecoveryReport {
    match RecoveryBatch::capture(context, &[Kind::Worktree, Kind::Clone]).await {
        Ok(Some(batch)) => batch.run(context).await,
        Ok(None) => RecoveryReport::default(),
        Err(_) => RecoveryReport {
            failed: 1,
            ..RecoveryReport::default()
        },
    }
}

/// Marks a daemon whose `worktree_delete_recovery` slot owns this machine's deleting
/// worktrees, whether Python or [`WorktreeDeleteRecovery`] fills it. The checkouts family
/// then recovers clones only, so no row has two owners.
pub struct WorktreeRecoverySlot;

/// The native `worktree_delete_recovery` step (`worker/recovery.py:219`): it takes the rows
/// deleting now and finishes them off the readiness path. As in Python, its own failures are
/// logged and never fail the slot.
#[derive(Default)]
pub struct WorktreeDeleteRecovery {
    task: Mutex<Option<JoinHandle<()>>>,
}

impl WorktreeDeleteRecovery {
    /// Keeps the running pass, and stops the one of an earlier lease lifetime.
    fn replace(&self, task: Option<JoinHandle<()>>) {
        let earlier = std::mem::replace(
            &mut *self.task.lock().unwrap_or_else(PoisonError::into_inner),
            task,
        );
        if let Some(earlier) = earlier {
            earlier.abort();
        }
    }
}

impl Drop for WorktreeDeleteRecovery {
    fn drop(&mut self) {
        self.replace(None);
    }
}

impl NativeRecoveryStep for WorktreeDeleteRecovery {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            match RecoveryBatch::capture(ctx, &[Kind::Worktree]).await {
                Ok(batch) => self.replace(batch.map(|batch| batch.schedule(ctx))),
                Err(_) => tracing::warn!(
                    target: "gobby",
                    "Worktree delete recovery could not read pending deletions"
                ),
            }
            Ok(StepOutput::Done)
        })
    }
}

/// A startup sweep can only act on the exact rows seen before readiness.
pub(crate) struct RecoveryBatch {
    authority: FenceCapture,
    #[cfg(unix)]
    machine: Uuid,
    rows: Vec<CapturedCheckout>,
}

struct CapturedCheckout {
    id: Uuid,
    kind: Kind,
    version: String,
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

    /// Runs the batch in the background, once the daemon had time to become ready.
    pub(crate) fn schedule(self, context: &FamilyContext) -> JoinHandle<()> {
        let context = context.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.run(&context).await;
        })
    }

    /// The checkouts of `kinds` that are deleting now on this machine.
    pub(crate) async fn capture(
        context: &FamilyContext,
        kinds: &[Kind],
    ) -> Result<Option<Self>, TransactionError> {
        let worktrees = kinds.iter().any(|kind| matches!(kind, Kind::Worktree));
        let clones = kinds.iter().any(|kind| matches!(kind, Kind::Clone));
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
                "SELECT id, is_clone, version FROM (
                     SELECT id, false AS is_clone, xmin::text AS version, created_at
                     FROM worktrees WHERE $2 AND machine_id=$1 AND status='deleting'
                     UNION ALL
                     SELECT id, true, xmin::text, created_at
                     FROM clones WHERE $3 AND machine_id=$1 AND status='deleting'
                 ) deleting ORDER BY created_at DESC, id, is_clone",
                &[&machine, &worktrees, &clones],
            )
            .await?
            .into_iter()
            .map(|row| {
                Ok(CapturedCheckout {
                    id: row.try_get(0)?,
                    kind: if row.try_get(1)? {
                        Kind::Clone
                    } else {
                        Kind::Worktree
                    },
                    version: row.try_get(2)?,
                })
            })
            .collect::<Result<_, tokio_postgres::Error>>()?;
        Ok(Some(Self {
            authority,
            #[cfg(unix)]
            machine,
            rows,
        }))
    }

    pub(crate) async fn run(self, context: &FamilyContext) -> RecoveryReport {
        let Self {
            authority,
            #[cfg(unix)]
            machine,
            rows,
        } = self;
        authority
            .clone()
            .scope(async {
                let mut report = RecoveryReport::default();
                for CapturedCheckout { id, kind, version } in rows {
                    report.attempted += 1;
                    match deletion::recover(context, kind, id, &version, &authority).await {
                        Ok(Outcome::Removed { .. } | Outcome::Missing) => report.completed += 1,
                        Ok(Outcome::Refused(reply)) => {
                            report.refused += 1;
                            let reason = match reply["error_code"].as_str() {
                                Some("receipt_missing") => "receipt_missing",
                                Some("receipt_invalid") => "receipt_invalid",
                                Some("receipt_intent_unproven") => "receipt_intent_unproven",
                                Some("receipt_version_changed") => "receipt_version_changed",
                                _ if reply["uncommitted_changes"] == true => "checkout_recovery_dirty",
                                _ => "checkout_recovery_refused",
                            };
                            tracing::warn!(checkout_id = %id, reason, "Checkout retirement needs attention");
                        }
                        Ok(Outcome::Incomplete(_)) | Err(_) => {
                            report.failed += 1;
                            tracing::warn!(checkout_id = %id, reason = "checkout_recovery_incomplete", "Checkout retirement needs attention");
                        }
                    }
                }
                #[cfg(unix)]
                if let Some(pool) = context.serve_pool() {
                    remove_obsolete_receipts(&pool, context.home(), machine).await;
                }
                report
            })
            .await
    }
}

#[cfg(unix)]
async fn remove_obsolete_receipts(
    pool: &gobby_core::postgres_pool::Pool,
    home: &std::path::Path,
    machine: uuid::Uuid,
) {
    use gobby_core::checkout_admission::{Kind as ReceiptKind, removal::Receipt};

    let root = home.to_owned();
    let Ok(receipts) =
        tokio::task::spawn_blocking(move || Receipt::cleanup_candidates(&root, machine)).await
    else {
        return;
    };
    for receipt in receipts {
        let reservation = &receipt.reservation;
        let Some(path) = reservation.path.to_str() else {
            continue;
        };
        let table = match reservation.kind {
            ReceiptKind::Worktree => "worktrees",
            ReceiptKind::Clone => "clones",
        };
        let obsolete = pool
            .fenced_transaction_until(
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
                None,
                async |tx| -> Result<bool, deletion::WriteError> {
                    if !deletion::try_admission_key(tx, machine, path).await? {
                        return Ok(false);
                    }
                    Ok(tx.query_opt(
                    &format!("SELECT 1 FROM {table} WHERE id=$1 AND machine_id=$2 AND project_id=$3
                           AND status='deleting' AND xmin::text=$4"),
                    &[&reservation.row, &machine, &reservation.project, &reservation.version],
                ).await?.is_none())
                },
            )
            .await;
        if matches!(obsolete, Ok(true)) {
            let home = home.to_owned();
            let _ = tokio::task::spawn_blocking(move || receipt.remove_completed(&home)).await;
        }
    }
}
