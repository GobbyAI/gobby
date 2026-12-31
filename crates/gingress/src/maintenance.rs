//! Pure hook retention and expiry operations, each with an explicit clock and bound.
//!
//! These are the callable halves of Python's periodic hook maintenance; scheduling, cadence
//! and selection stay with the shared activation owner. Every cutoff is strict: a row or file
//! exactly at its boundary is retained.

use chrono::{DateTime, Datelike, SecondsFormat, TimeDelta, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::hook_rows::HookMutationScope;
use uuid::Uuid;

pub use crate::inbox::retention::{
    DirectoryPrune, prune_inbox_temps, prune_processed_markers, prune_quarantine,
};

/// Python `HOOK_RECEIPT_IDEMPOTENCY_WINDOW`.
pub const HOOK_RECEIPT_RETENTION: TimeDelta = TimeDelta::hours(24);
/// Python `HOOK_RECEIPT_PRUNE_MAX_ENTRIES`.
pub const HOOK_RECEIPT_PRUNE_MAX_ENTRIES: usize = 100_000;
/// Python `THREAD_HOST_MAX_AGE_HOURS`.
pub const THREAD_HOST_RETENTION: TimeDelta = TimeDelta::hours(7 * 24);
/// Python `STARTUP_MARK_MAX_AGE_HOURS`.
pub const STARTUP_MARK_RETENTION: TimeDelta = TimeDelta::hours(7 * 24);

/// Retire hook receipts and force-continue budgets for one admitted session.
pub async fn retire_session_hook_effects(
    pool: &Pool,
    session: Uuid,
    scope: HookMutationScope,
    source: &str,
    external_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let budgets = pool
        .transaction(None, async |tx: &Transaction<'_>| {
            let row = tx
                .query_opt(
                    "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
                     AND source = $4 AND external_id = $5 FOR SHARE",
                    &[
                        &session,
                        &scope.machine_id,
                        &scope.project_id,
                        &source,
                        &external_id,
                    ],
                )
                .await?;
            if row.is_none() {
                return Ok(0);
            }
            retire_session_hook_effects_in(tx, session, now).await
        })
        .await?;
    Ok(budgets)
}

/// Retire hook effects after the caller has authorized and locked the session row.
pub async fn retire_session_hook_effects_in(
    tx: &Transaction<'_>,
    session: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, TransactionError> {
    tx.execute(
        "UPDATE hook_receipt_effects
         SET state = 'terminal-undelivered', transition_at = $2::text::timestamptz
         WHERE session_id = $1 AND state IN ('prepared', 'released')",
        &[&session, &timestamp(now)],
    )
    .await?;
    tx.execute(
        "DELETE FROM hook_force_continue_budgets WHERE session_id = $1",
        &[&session],
    )
    .await
}

/// One bounded prune pass over terminal receipt rows and stale force-continue budgets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReceiptPrune {
    pub deleted: u64,
    pub budgets_deleted: u64,
    /// True when either batch reached the limit, so a backlog may remain.
    pub truncated: bool,
}

/// Deletes receipts and budgets last moved more than 24 hours before `now`.
///
/// Acknowledged and terminal-undelivered receipts expire, and so does any `live-` receipt,
/// since a live decision has no replayable request. Prepared and released spool receipts stay
/// eligible for redelivery. Receipts and budgets are bounded independently by `limit`, in one
/// transaction.
pub async fn prune_hook_receipts(
    pool: &Pool,
    now: DateTime<Utc>,
    limit: usize,
) -> anyhow::Result<ReceiptPrune> {
    if limit == 0 {
        return Ok(ReceiptPrune::default());
    }
    let cutoff = timestamp(now - HOOK_RECEIPT_RETENTION);
    let bound = i64::try_from(limit)?;
    let (deleted, budgets_deleted) = pool
        .transaction(None, async |txn: &Transaction<'_>| {
            let deleted = txn
                .execute(
                    "DELETE FROM hook_receipt_effects WHERE receipt_id IN (
                       SELECT receipt_id FROM hook_receipt_effects
                       WHERE (state IN ('acknowledged', 'terminal-undelivered')
                              OR starts_with(original_envelope_id, 'live-'))
                         AND transition_at < $1::text::timestamptz
                       ORDER BY transition_at ASC
                       LIMIT $2)",
                    &[&cutoff, &bound],
                )
                .await?;
            let budgets = txn
                .execute(
                    "DELETE FROM hook_force_continue_budgets
                     WHERE (session_id, execution_num) IN (
                       SELECT session_id, execution_num FROM hook_force_continue_budgets
                       WHERE updated_at < $1::text::timestamptz
                       ORDER BY updated_at ASC
                       LIMIT $2)",
                    &[&cutoff, &bound],
                )
                .await?;
            Ok::<_, TransactionError>((deleted, budgets))
        })
        .await?;
    let limit = limit as u64;
    Ok(ReceiptPrune {
        deleted,
        budgets_deleted,
        truncated: deleted == limit || budgets_deleted == limit,
    })
}

/// Terminalizes prepared and released receipts and deletes budgets of expired sessions.
///
/// Returns the number of budgets deleted, as Python's `retire_expired_session_hook_effects`.
pub async fn retire_expired_session_hook_effects(
    pool: &Pool,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let now = timestamp(now);
    let budgets = pool
        .transaction(None, async |txn: &Transaction<'_>| {
            txn.execute(
                "UPDATE hook_receipt_effects
                 SET state = 'terminal-undelivered', transition_at = $1::text::timestamptz
                 WHERE state IN ('prepared', 'released')
                   AND session_id IN (SELECT id FROM sessions WHERE status = 'expired')",
                &[&now],
            )
            .await?;
            txn.execute(
                "DELETE FROM hook_force_continue_budgets
                 WHERE session_id IN (SELECT id FROM sessions WHERE status = 'expired')",
                &[],
            )
            .await
        })
        .await?;
    Ok(budgets)
}

/// Deletes Codex thread-host registrations unrefreshed for seven days whose thread has no
/// live terminal Codex session on the same machine.
pub async fn prune_thread_hosts(pool: &Pool, now: DateTime<Utc>) -> anyhow::Result<u64> {
    delete_older_than(
        pool,
        "DELETE FROM codex_thread_hosts h
         WHERE h.seen_at < $1::text::timestamptz
           AND NOT EXISTS (
             SELECT 1 FROM sessions s
             WHERE s.machine_id::text = h.machine_id::text
               AND s.external_id::text = h.external_id::text
               AND s.source = 'codex' AND s.session_type = 'terminal'
               AND s.status IN ('active', 'paused', 'waiting', 'idle', 'interrupted',
                                'awaiting_input', 'awaiting_approval', 'awaiting_handoff'))",
        now - THREAD_HOST_RETENTION,
    )
    .await
}

/// Deletes startup marks older than seven days that no registration consumed.
pub async fn prune_startup_marks(pool: &Pool, now: DateTime<Utc>) -> anyhow::Result<u64> {
    delete_older_than(
        pool,
        "DELETE FROM session_startup_marks WHERE created_at < $1::text::timestamptz",
        now - STARTUP_MARK_RETENTION,
    )
    .await
}

/// Deletes workflow audit entries older than `retention_days`
/// (`session_lifecycle.workflow_audit_retention_days`, default 7).
///
/// A retention reaching before year 1 deletes nothing: no audit row is that old, and Python's
/// cleanup reports zero when its interval leaves the timestamp range.
pub async fn prune_workflow_audit(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: u32,
) -> anyhow::Result<u64> {
    let cutoff = TimeDelta::try_days(i64::from(retention_days))
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| cutoff.year() >= 1);
    let Some(cutoff) = cutoff else {
        return Ok(0);
    };
    delete_older_than(
        pool,
        "DELETE FROM workflow_audit_log WHERE \"timestamp\" < $1::text::timestamptz",
        cutoff,
    )
    .await
}

async fn delete_older_than(
    pool: &Pool,
    statement: &str,
    cutoff: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let cutoff = timestamp(cutoff);
    let deleted = pool
        .transaction(None, async |txn: &Transaction<'_>| {
            txn.execute(statement, &[&cutoff]).await
        })
        .await?;
    Ok(deleted)
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::{postgres::connect_readwrite_without_grant, postgres_pool::PoolSettings};
    use gobby_test_support::{
        database::start_run_database,
        hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
    };

    use super::*;

    #[test]
    fn retire_session_hook_effects_includes_live_session_and_preserves_neighbor()
    -> anyhow::Result<()> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        anyhow::ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = start_run_database(&guard)?;
        let mut admin = connect_readwrite_without_grant(database.url())?;
        admin.batch_execute(
            "CREATE TABLE sessions (id uuid PRIMARY KEY, machine_id uuid, project_id uuid,
                                    source text, external_id text, status text);
             CREATE TABLE hook_receipt_effects (receipt_id uuid PRIMARY KEY, session_id uuid,
                                    state text, transition_at timestamptz DEFAULT now());
             CREATE TABLE hook_force_continue_budgets (session_id uuid, execution_num integer,
                                    PRIMARY KEY(session_id, execution_num));
             GRANT SELECT, UPDATE ON sessions, hook_receipt_effects TO gobby_daemon_runtime;
             GRANT SELECT, DELETE ON hook_force_continue_budgets TO gobby_daemon_runtime;",
        )?;
        let scope = HookMutationScope {
            machine_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let owned = Uuid::from_u128(3);
        let neighbor = Uuid::from_u128(4);
        for (id, external) in [(owned, "owned"), (neighbor, "neighbor")] {
            admin.execute(
                "INSERT INTO sessions VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&id, &scope.machine_id, &scope.project_id, &external],
            )?;
            admin.execute(
                "INSERT INTO hook_force_continue_budgets VALUES ($1, 1)",
                &[&id],
            )?;
        }
        for (receipt, session, state) in [
            (5, owned, "prepared"),
            (6, owned, "released"),
            (7, owned, "acknowledged"),
            (8, neighbor, "prepared"),
        ] {
            admin.execute("INSERT INTO hook_receipt_effects (receipt_id, session_id, state) VALUES ($1, $2, $3)",
                &[&Uuid::from_u128(receipt), &session, &state])?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-single-session-hook-retirement-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let mismatched = runtime.block_on(retire_session_hook_effects(
            &pool, neighbor, scope, "claude", "owned", now,
        ))?;
        let retired = runtime.block_on(retire_session_hook_effects(
            &pool, owned, scope, "claude", "owned", now,
        ))?;
        let retried = runtime.block_on(retire_session_hook_effects(
            &pool, owned, scope, "claude", "owned", now,
        ))?;
        let receipts: Vec<(String, bool)> = admin.query(
            "SELECT state, transition_at = '1970-01-01 00:00:00+00' FROM hook_receipt_effects ORDER BY receipt_id", &[],
        )?.into_iter().map(|row| (row.get(0), row.get(1))).collect();
        let surviving: Vec<Uuid> = admin
            .query("SELECT session_id FROM hook_force_continue_budgets", &[])?
            .into_iter()
            .map(|row| row.get(0))
            .collect();

        assert_eq!((mismatched, retired, retried), (0, 1, 0));
        assert_eq!(
            receipts,
            [
                ("terminal-undelivered".into(), true),
                ("terminal-undelivered".into(), true),
                ("acknowledged".into(), false),
                ("prepared".into(), false)
            ]
        );
        assert_eq!(surviving, [neighbor]);
        Ok(())
    }
}
