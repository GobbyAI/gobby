//! Retiring delivery obligations an obsolete producer can no longer settle
//! (Python `hook_receipts.py:310-330`). No route calls it yet.

use gobby_core::postgres_pool::{Pool, TransactionError};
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
) -> Result<u64, TransactionError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "WITH owned AS (
                 SELECT s.id FROM sessions s
                 WHERE s.machine_id = $2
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
            &[&envelope_id, &machine],
        )
        .await
    })
    .await
}
