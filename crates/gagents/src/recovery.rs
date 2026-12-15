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
    let rows = conn.query("SELECT id FROM worktrees WHERE machine_id=$1 AND status='deleting' ORDER BY created_at DESC, id", &[&machine]).await;
    drop(conn);
    let Ok(rows) = rows else {
        report.failed += 1;
        return report;
    };
    for row in rows {
        report.attempted += 1;
        match deletion::delete(
            context,
            Kind::Worktree,
            row.get(0),
            None,
            None,
            Options::default(),
            LocalRemovalSurface::Recovery,
        )
        .await
        {
            Ok(Outcome::Removed { .. } | Outcome::Missing) => report.completed += 1,
            Ok(Outcome::Refused(_)) => report.refused += 1,
            Ok(Outcome::Incomplete(_)) | Err(_) => report.failed += 1,
        }
    }
    report
}
