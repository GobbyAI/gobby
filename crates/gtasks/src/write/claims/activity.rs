//! The claiming session's activity: its confirmation before a claim, and the check that it
//! still holds inside the claim transaction.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::super::WriteError;
use super::super::claim_transfer::edit_adoption::Observed;
use super::session_claim::adopt_observed;
use super::{record_successful_claim, refuse_unadopted_edits};

/// Confirms that a session is active before it claims a task. The sessions crate owns that write
/// and depends on this one, so the daemon binds it.
pub trait SessionActivity: Send + Sync {
    /// Python's `update_session_status(session, "active", activity_confirmed=True)`
    /// (src/gobby/storage/sessions/_manager.py:313-358), committed before this answers. The
    /// write applies only while the session is in `project`, the caller's, and within the
    /// sessions crate's revival horizon. True only when the session is active afterwards, so
    /// one past the horizon answers false where Python's unchanged row counts as confirmed
    /// (coordinator ruling 445eaa37).
    fn confirm(&self, session: Uuid, project: Uuid) -> BoxFut<'_, bool>;
}

/// Hold the claimant active in `project_id` until `tx` ends. A writer of this session may lock its
/// row again later in `tx`, so the first lock is already `FOR NO KEY UPDATE`: two transactions that
/// both upgraded a shared lock would deadlock.
pub(super) async fn require_active_claimant(
    tx: &Transaction<'_>,
    claimant: Uuid,
    project_id: Uuid,
) -> Result<(), WriteError> {
    tx.query_opt(
        "SELECT 1 FROM sessions
         WHERE id = $1 AND project_id = $2 AND status = 'active' FOR NO KEY UPDATE",
        &[&claimant, &project_id],
    )
    .await?
    .map(|_| ())
    .ok_or_else(|| {
        WriteError::Invalid("A claim requires an active session in the task project".to_owned())
    })
}

/// The claimant's records of a task `tx` inserted already owned by it, under the checks
/// [`super::claim_locked`] makes, once the task adopted the pre-claim edits in `observed`. It
/// takes the session-variable lock, so it comes after `tx`'s other locks and task rows, as that
/// lock does in a claim.
pub(crate) async fn record_created_claim(
    tx: &Transaction<'_>,
    task_id: &str,
    claimant: Uuid,
    project_id: Uuid,
    observed: &Observed,
) -> Result<(), WriteError> {
    tx.acquire_lock(&SessionVariableTransfer::new([claimant]))
        .await?;
    require_active_claimant(tx, claimant, project_id).await?;
    adopt_observed(tx, claimant, task_id, observed).await?;
    refuse_unadopted_edits(tx, claimant, &claimant.to_string()).await?;
    record_successful_claim(tx, task_id, claimant, None, false).await
}
