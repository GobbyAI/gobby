//! Start-time reconciliation of worktree rows left in the deleting state.

use crate::{
    deletion::{self, Kind, Options, Outcome},
    effects::LocalRemovalSurface,
};
use gobby_core::{family::FamilyContext, machine::read_machine_id_from_home};
use uuid::Uuid;

/// Counts for one recovery pass, including refusals that retain deleting rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub attempted: usize,
    pub completed: usize,
    pub refused: usize,
    pub failed: usize,
}

/// Reconcile only this machine's deleting worktrees, without forcing removal.
pub async fn recover_deleting(context: &FamilyContext) -> RecoveryReport {
    let mut report = RecoveryReport::default();
    let Some(pool) = context.serve_pool() else {
        return report;
    };
    let Some(machine) = read_machine_id_from_home(context.home())
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        return report;
    };
    let Ok(conn) = pool.get().await else {
        report.failed += 1;
        return report;
    };
    let rows = conn.query(
        "SELECT id, is_clone FROM (
             SELECT id, false AS is_clone, created_at FROM worktrees WHERE machine_id=$1 AND status='deleting'
             UNION ALL
             SELECT id, true, created_at FROM clones WHERE machine_id=$1 AND status='deleting'
         ) deleting ORDER BY created_at DESC, id",
        &[&machine],
    ).await;
    drop(conn);
    let Ok(rows) = rows else {
        report.failed += 1;
        return report;
    };
    for row in rows {
        report.attempted += 1;
        let id: uuid::Uuid = row.get(0);
        let kind = if row.get(1) {
            Kind::Clone
        } else {
            Kind::Worktree
        };
        match deletion::delete(
            context,
            kind,
            id,
            None,
            None,
            Options::default(),
            LocalRemovalSurface::Recovery,
        )
        .await
        {
            Ok(Outcome::Removed { .. } | Outcome::Missing) => report.completed += 1,
            Ok(Outcome::Refused(reply)) => {
                report.refused += 1;
                let reason = match reply["error_code"].as_str() {
                    Some("receipt_missing") => "receipt_missing",
                    Some("receipt_invalid") => "receipt_invalid",
                    Some("receipt_version_changed") => "receipt_version_changed",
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
    remove_obsolete_receipts(&pool, context.home(), machine).await;
    report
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
