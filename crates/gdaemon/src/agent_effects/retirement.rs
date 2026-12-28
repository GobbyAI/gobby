//! Revalidate a committed checkout reservation immediately before external effects.

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use gobby_agents::effects::{LocalRemovalSurface, LocalRemoveOutcome, LocalWorkspaceRemove};
use gobby_core::checkout_admission::removal::{
    Receipt, ReceiptError, ReceiptIntent, Reservation, legacy_worktree_removed,
};
use gobby_core::checkout_admission::{self, Key, Kind};
use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use uuid::Uuid;

use super::{incomplete, refused};

pub(super) struct Guard {
    receipt: Receipt,
    home: std::path::PathBuf,
    pool: Arc<Pool>,
    capture: FenceCapture,
    leaving_session: Option<Uuid>,
}

impl Guard {
    pub(super) fn begin(
        home: &std::path::Path,
        request: &LocalWorkspaceRemove,
        pool: Arc<Pool>,
    ) -> Result<Option<Self>, LocalRemoveOutcome> {
        let Some(admission) = &request.admission else {
            if request.surface == LocalRemovalSurface::Recovery {
                return Err(refused(
                    "Checkout recovery requires an admitted reservation",
                    "checkout_reservation_changed",
                ));
            }
            return Ok(None);
        };
        let reservation = &admission.reservation;
        let capture = &admission.authority;
        check_database(&pool, capture, reservation, request.leaving_session).map_err(|_| {
            refused(
                "Checkout reservation could not be revalidated",
                "checkout_reservation_changed",
            )
        })?;
        let receipt = match Receipt::load(home, reservation) {
            Ok(receipt) => receipt,
            Err(ReceiptError::Missing)
                if request.surface == LocalRemovalSurface::Recovery
                    && reservation.kind == Kind::Worktree
                    && request.branch_name.as_deref().is_some_and(|branch| {
                        legacy_worktree_removed(&reservation.path, &reservation.source, branch)
                            .unwrap_or(false)
                    }) =>
            {
                return Err(LocalRemoveOutcome::Removed);
            }
            Err(error) => {
                return Err(refused(
                    "Checkout retirement has no current receipt",
                    match error {
                        ReceiptError::Missing => "receipt_missing",
                        ReceiptError::Invalid => "receipt_invalid",
                        ReceiptError::Changed => "receipt_version_changed",
                        ReceiptError::Busy => "receipt_busy",
                    },
                ));
            }
        };
        if receipt.intent == ReceiptIntent::Unknown
            || receipt.intent == ReceiptIntent::Abandon && reservation.kind != Kind::Worktree
            || request.surface.requires_expiry_proof() && receipt.intent != ReceiptIntent::Expire
        {
            return Err(refused(
                "Checkout receipt does not prove the retirement intent",
                "receipt_intent_unproven",
            ));
        }
        if receipt.intent == ReceiptIntent::Expire
            && reservation.kind == Kind::Worktree
            && request.merged_into.is_none()
        {
            return Err(refused(
                "Landing branch unavailable",
                "merge_target_unresolvable",
            ));
        }
        if capture
            .captured_epoch()
            .is_none_or(|epoch| epoch < receipt.epoch)
        {
            return Err(refused(
                "Checkout receipt belongs to a later lease",
                "receipt_version_changed",
            ));
        }
        let guard = Self {
            receipt,
            home: home.to_owned(),
            pool,
            capture: capture.clone(),
            leaving_session: request.leaving_session,
        };
        let reservation = &guard.receipt.reservation;
        match reservation.path.symlink_metadata() {
            Ok(_) => guard.check_tree()?,
            Err(error) if error.kind() == ErrorKind::NotFound => guard.check_source()?,
            Err(_) => return Err(guard.changed()),
        }
        Ok(Some(guard))
    }

    fn check_source(&self) -> Result<(), LocalRemoveOutcome> {
        let reservation = &self.receipt.reservation;
        self.receipt
            .witness
            .check_source(&reservation.path, &reservation.source)
            .map_err(|_| self.changed())
    }

    fn check_tree(&self) -> Result<(), LocalRemoveOutcome> {
        let reservation = &self.receipt.reservation;
        if !self.receipt.witness.names_checkout(&reservation.path) {
            return Err(self.changed());
        }
        self.receipt
            .witness
            .check_present(reservation.kind, &reservation.path, &reservation.source)
            .map_err(|_| {
                refused(
                    "Checkout configuration or refs changed",
                    "checkout_witness_changed",
                )
            })
    }

    fn changed(&self) -> LocalRemoveOutcome {
        incomplete(
            "Checkout identity changed",
            "checkout_identity_changed",
            false,
        )
    }

    pub(super) fn before_tree_effect(&self) -> Result<(), LocalRemoveOutcome> {
        self.check_tree()?;
        self.before_effect()
    }

    pub(super) fn before_target_cleanup(&self) -> Result<(), LocalRemoveOutcome> {
        self.check_source()?;
        match self.receipt.reservation.path.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => self.before_effect(),
            _ => Err(self.changed()),
        }
    }

    pub(super) fn retains_branch(&self) -> bool {
        self.receipt.intent == ReceiptIntent::Abandon
    }

    pub(super) fn expires_checkout(&self) -> bool {
        self.receipt.intent == ReceiptIntent::Expire
    }

    pub(super) fn completed_expiry(
        &self,
        request: &LocalWorkspaceRemove,
    ) -> Result<(), LocalRemoveOutcome> {
        let reservation = &self.receipt.reservation;
        if reservation.kind == Kind::Worktree
            && !request.branch_name.as_deref().is_some_and(|branch| {
                legacy_worktree_removed(&reservation.path, &reservation.source, branch)
                    .unwrap_or(false)
            })
        {
            let target = request.merged_into.as_deref().ok_or_else(|| {
                refused("Landing branch unavailable", "merge_target_unresolvable")
            })?;
            self.receipt
                .witness
                .verify_recorded_merge(&reservation.source, target)
                .map_err(|_| {
                    incomplete(
                        "Checkout expiry cannot prove that the Git removal completed",
                        "checkout_expiry_unproven",
                        true,
                    )
                })?;
            self.finish_worktree()?;
        }
        self.before_target_cleanup()
    }

    pub(super) fn finish_worktree(&self) -> Result<(), LocalRemoveOutcome> {
        let reservation = &self.receipt.reservation;
        let witness = &self.receipt.witness;
        let result = if self.retains_branch() {
            witness.check_retained_branch(&reservation.path, &reservation.source)
        } else {
            witness.delete_branch(&reservation.path, &reservation.source, || {
                self.before_effect().is_ok()
            })
        };
        result.map_err(|_| {
            incomplete(
                "Checkout branch disposition could not be verified",
                "checkout_ref_changed",
                true,
            )
        })
    }

    pub(super) fn before_effect(&self) -> Result<(), LocalRemoveOutcome> {
        if Receipt::load(&self.home, &self.receipt.reservation)
            .ok()
            .as_ref()
            != Some(&self.receipt)
        {
            return Err(stale());
        }
        check_database(
            &self.pool,
            &self.capture,
            &self.receipt.reservation,
            self.leaving_session,
        )
    }
}

fn check_database(
    pool: &Pool,
    capture: &FenceCapture,
    reservation: &Reservation,
    leaving_session: Option<Uuid>,
) -> Result<(), LocalRemoveOutcome> {
    let path = reservation.path.to_str().ok_or_else(stale)?;
    let source = reservation.source.to_str().ok_or_else(stale)?;
    let key = Key::new(reservation.machine, &resolve_user_path(&reservation.path))
        .map_err(|_| stale())?;
    let (table, column) = match reservation.kind {
        Kind::Worktree => ("worktrees", "worktree_path"),
        Kind::Clone => ("clones", "clone_path"),
    };
    let current = tokio::runtime::Handle::current().block_on(capture.clone().scope(async {
        pool.fenced_transaction_until(
            tokio::time::Instant::now() + Duration::from_secs(5),
            None,
            async |tx| -> Result<bool, checkout_admission::Error> {
                key.try_acquire(tx).await?;
                let row = tx
                    .query_opt(
                        &format!(
                            "SELECT w.agent_session_id FROM {table} w JOIN project_checkouts pc
                        ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                        WHERE w.id=$1 AND w.machine_id=$2 AND w.project_id=$3 AND w.{column}=$4
                          AND pc.root_path=$5 AND w.status='deleting' AND w.xmin::text=$6
                        FOR UPDATE OF w"
                        ),
                        &[
                            &reservation.row,
                            &reservation.machine,
                            &reservation.project,
                            &path,
                            &source,
                            &reservation.version,
                        ],
                    )
                    .await?;
                let Some(row) = row else {
                    return Ok(false);
                };
                if let Some(session) = leaving_session
                    && tx.query_opt(
                        "SELECT 1 FROM sessions WHERE id=$1 AND machine_id=$2 AND project_id=$3",
                        &[&session, &reservation.machine, &reservation.project],
                    ).await?.is_none() {
                        return Ok(false);
                    }
                if checkout_admission::occupied_except(
                    tx,
                    reservation.machine,
                    (reservation.kind == Kind::Worktree).then_some(reservation.row),
                    row.get(0),
                    path,
                    leaving_session,
                )
                .await?
                {
                    return Ok(false);
                }
                tx.check_external_authority(pool).await?;
                Ok(true)
            },
        )
        .await
    }));
    let still_current = capture.is_armed_for(pool) && capture.is_current();
    if !still_current {
        capture.note_refused();
    }
    if matches!(current, Ok(true)) && still_current && !capture.refused() {
        Ok(())
    } else {
        Err(stale())
    }
}

fn stale() -> LocalRemoveOutcome {
    incomplete(
        "Checkout reservation could not be revalidated",
        "checkout_reservation_changed",
        false,
    )
}
