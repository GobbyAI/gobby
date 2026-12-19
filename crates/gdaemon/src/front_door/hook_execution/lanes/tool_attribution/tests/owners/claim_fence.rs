//! A settled edit counts for its task only while the settlement holds the claimed task row.
//! Another writer of that row is either releasing the claim or doing something harmless.

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use gobby_core::postgres_pool::TransactionError;
use tokio_postgres::{IsolationLevel, error::SqlState};

use super::*;

/// The claim release of `escalate_in` (gtasks write/transitions.rs), which takes no
/// session-variable lock.
const ESCALATE: &str = "UPDATE tasks SET claimed_by_session_id = NULL, escalated_at = now(),
         escalation_reason = 'fixture', is_escalated = TRUE, updated_at = now()
     WHERE id = $1";
const TOUCH: &str = "UPDATE tasks SET updated_at = now() WHERE id = $1";

/// Whether another transaction has tried to lock a task row: the table lock that such a
/// statement takes lasts until its transaction ends.
const ROW_LOCK_TRIED: &str = "SELECT EXISTS (
         SELECT 1 FROM pg_locks
         WHERE locktype = 'relation' AND relation = 'tasks'::regclass
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND mode = 'RowShareLock' AND granted AND pid <> pg_backend_pid())";

/// Far above the settlement's own limit; only a wait on the row lock reaches it.
const HUNG: Duration = Duration::from_secs(5);

/// A registered shell call of `OWNER` under `TASK` that has written `ours.rs`.
async fn written_call(fixture: &Fixture, lanes: &Lanes) -> anyhow::Result<HookEvent> {
    register(fixture, MACHINE).await?;
    fixture.seed(OWNER, &bound_call(fixture.root()?)).await?;
    let event = event(fixture, SessionSource::Claude, bash("make files"))?;
    receipts(lanes, LOCAL).begin(&event, &OWNER).await?;
    fixture.write("ours.rs", "shell output")?;
    Ok(event)
}

/// Settles the call while another connection holds the task row under `update`, and commits
/// that update once the settlement has tried to lock the row. Answers whether it tried, and
/// the stored variables.
async fn settle_during(fixture: &Fixture, update: &str) -> anyhow::Result<(bool, Value)> {
    let lanes = lanes(fixture, None);
    let event = written_call(fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);
    let mut client = fixture.pool.get().await?;
    let busy = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .await?;
    assert_eq!(busy.execute(update, &[&TASK]).await?, 1);

    let settled = Cell::new(false);
    let settle = async {
        let result = receipts
            .record_worktree_shell_writes(&event, &OWNER, None)
            .await;
        settled.set(true);
        result
    };
    let commit = async {
        let mut tried = false;
        while !tried && !settled.get() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            tried = busy.query_one(ROW_LOCK_TRIED, &[]).await?.get(0);
        }
        // Stay busy past the first try, so that one try is not enough.
        tokio::time::sleep(Duration::from_millis(50)).await;
        busy.commit().await?;
        anyhow::Ok(tried)
    };
    let (settled, tried) =
        tokio::time::timeout(HUNG, async { tokio::join!(settle, commit) }).await?;
    settled?;
    let tried = tried?;
    drop(client);
    Ok((tried, fixture.variables(OWNER).await?))
}

/// No ledger gives the task anything, and the edit stays recorded for the session.
fn assert_unclaimed(stored: &Value, root: &str) {
    let task = TASK.to_string();
    for ledger in [
        "task_edited_files",
        "task_edited_file_times",
        "task_live_edit_starts",
        "task_edited_file_checkouts",
        "task_edited_file_checkouts_history",
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
    ] {
        assert!(stored[ledger][&task].is_null(), "{ledger}: {stored}");
    }
    assert_eq!(
        stored["session_unclaimed_edits"][root]["ours.rs"],
        json!({"digest": blob("shell output"), "edited_at": 150.0})
    );
    assert!(stored["worktree_shell_calls"].is_null(), "{stored}");
}

#[tokio::test]
async fn a_release_left_open_never_blocks_the_settlement_or_credits_the_task() -> anyhow::Result<()>
{
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);
    let mut client = fixture.pool.get().await?;
    let release = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .await?;
    assert_eq!(release.execute(ESCALATE, &[&TASK]).await?, 1);

    let started = Instant::now();
    tokio::time::timeout(
        HUNG,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await
    .with_context(|| format!("the settlement waited {:?}", started.elapsed()))??;

    // The release is still open here.
    let stored = fixture.variables(OWNER).await?;
    release.commit().await?;
    assert_unclaimed(&stored, fixture.root()?);
    Ok(())
}

#[tokio::test]
async fn a_credited_settlement_holds_only_its_task_row_until_commit() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture.write("ours.rs", "shell output")?;
    fixture.seed(OWNER, &bound_call(root)).await?;
    let paths = names(&["ours.rs"]);
    let checkout = fixture.checkout(OWNER);
    // The lock an update of the claim takes.
    let free = async |task: Uuid| -> anyhow::Result<bool> {
        Ok(fixture
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT 1 FROM tasks WHERE id = $1 FOR NO KEY UPDATE SKIP LOCKED",
                &[&task],
            )
            .await?
            .is_some())
    };

    let (isolation, task_free, other_free) = fixture
        .pool
        .transaction(None, async |txn| -> anyhow::Result<_> {
            LaneShellLedger
                .record(
                    txn,
                    ShellEdits {
                        checkout,
                        paths: &paths,
                        task_started_at: Some(120.0),
                        edited_at: 150.0,
                    },
                )
                .await?;
            let isolation: String = txn
                .query_one("SELECT current_setting('transaction_isolation')", &[])
                .await?
                .get(0);
            Ok((isolation, free(TASK).await?, free(OTHER_TASK).await?))
        })
        .await?;

    assert_eq!(isolation, "read committed");
    assert!(!task_free, "another writer could release the claim");
    assert!(other_free, "an unrelated claimed task was locked");
    assert!(free(TASK).await?, "the row stayed locked after the commit");
    let stored = fixture.variables(OWNER).await?;
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"])
    );
    Ok(())
}

#[tokio::test]
async fn an_escalation_that_commits_during_the_settlement_leaves_no_task_entry()
-> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let (tried, stored) = settle_during(&fixture, ESCALATE).await?;

    assert_unclaimed(&stored, fixture.root()?);
    assert!(tried, "the settlement never tried to hold the task row");
    Ok(())
}

#[tokio::test]
async fn a_harmless_update_during_the_settlement_keeps_the_task() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let (tried, stored) = settle_during(&fixture, TOUCH).await?;

    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"]),
        "{stored}"
    );
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(tried, "the settlement never tried to hold the task row");
    Ok(())
}

/// `SKIP LOCKED` skips a locked row, but still waits for a locked table.
#[tokio::test]
async fn a_claim_query_that_cannot_run_ends_the_settlement_and_stores_nothing() -> anyhow::Result<()>
{
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);
    let had_edits = async || -> anyhow::Result<Option<bool>> {
        Ok(fixture
            .pool
            .get()
            .await?
            .query_one("SELECT had_edits FROM sessions WHERE id = $1", &[&OWNER])
            .await?
            .get(0))
    };
    let before = (fixture.variables(OWNER).await?, had_edits().await?);
    let mut client = fixture.pool.get().await?;
    let blocker = client.transaction().await?;
    blocker
        .batch_execute("LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
        .await?;

    let error = tokio::time::timeout(
        HUNG,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await
    .context("the settlement waited for the table")?
    .expect_err("the settlement recorded an edit without reading the claim");

    // The table is still locked here.
    let after = (fixture.variables(OWNER).await?, had_edits().await?);
    blocker.rollback().await?;
    let code = match error.downcast_ref() {
        Some(TransactionError::Server(error)) => error.code(),
        _ => None,
    };
    assert!(
        [&SqlState::LOCK_NOT_AVAILABLE, &SqlState::QUERY_CANCELED]
            .map(Some)
            .contains(&code),
        "{error:#}"
    );
    assert_eq!(after, before);
    Ok(())
}
