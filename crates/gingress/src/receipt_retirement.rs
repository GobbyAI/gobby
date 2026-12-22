//! Retiring delivery obligations an obsolete producer can no longer settle
//! (Python `hook_receipts.py:310-330`). No route calls it yet.

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::hook_rows::HookMutationScope;
use uuid::Uuid;

/// Move `machine`'s prepared or released receipts carried by `envelope_id` to
/// terminal-undelivered, returning how many moved. Another machine's receipts, and receipts
/// already settled, stay as they are.
///
/// The owning sessions are locked first, under the caller-machine predicate and in id order,
/// so a session reassigned to another machine before the update cannot have its receipts
/// retired by the machine that held it.
pub(crate) async fn terminalize_for_envelope(
    pool: &Pool,
    envelope_id: &str,
    machine: Uuid,
    binding: Option<(Uuid, HookMutationScope)>,
) -> Result<Option<u64>, TransactionError> {
    let session = binding.map(|(session, _)| session);
    let project = binding.map(|(_, scope)| scope.project_id);
    pool.transaction(None, async |tx| {
        if let Some((session, scope)) = binding {
            let held = tx
                .query_opt(
                    "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2
                 AND project_id = $3 FOR SHARE",
                    &[&session, &scope.machine_id, &scope.project_id],
                )
                .await?;
            if scope.machine_id != machine || held.is_none() {
                return Ok(None);
            }
        }
        tx.execute(
            "WITH owned AS (
                 SELECT s.id FROM sessions s
                 WHERE s.machine_id = $2
                   AND ($3::uuid IS NULL OR (s.id = $3 AND s.project_id = $4))
                   AND s.id IN (SELECT r.session_id FROM hook_receipt_effects r
                                WHERE r.current_envelope_id = $1
                                  AND r.state IN ('prepared', 'released'))
                 ORDER BY s.id
                 FOR SHARE
             )
             UPDATE hook_receipt_effects
             SET state = 'terminal-undelivered', transition_at = now()
             WHERE current_envelope_id = $1 AND state IN ('prepared', 'released')
               AND session_id IN (SELECT id FROM owned)",
            &[&envelope_id, &machine, &session, &project],
        )
        .await
        .map(Some)
    })
    .await
}
