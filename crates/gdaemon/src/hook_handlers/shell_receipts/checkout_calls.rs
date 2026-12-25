//! The lock of one checkout and the search for the calls in flight there, as shell receipts and
//! edit hooks both use them. Take the checkout lock first, then search, then lock the sessions
//! found: a call that registers in between is then never missed.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::Transaction;
use gobby_sessions::hook_rows::HookMutationScope;
use serde_json::Value;
use uuid::Uuid;

use super::store::current;

/// Serializes the native begin and end of calls in this checkout across sessions, until `txn`
/// ends. A caller with several checkouts locks them in path order.
pub(crate) async fn lock_checkout(
    txn: &Transaction<'_>,
    scope: HookMutationScope,
    root: &str,
) -> anyhow::Result<()> {
    let key = format!(
        "hook-shell:{}:{}:{root}",
        scope.machine_id, scope.project_id
    );
    txn.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&key],
    )
    .await?;
    Ok(())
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
