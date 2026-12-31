//! A settled edit counts for its task only while the settlement holds the claimed task row.
//! Another writer of that row is either releasing the claim or doing something harmless.

use std::{
    cell::Cell,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use gobby_core::postgres_pool::{
    Transaction, TransactionError,
    park::{self, Phase},
};
use tokio_postgres::IsolationLevel;

use super::*;
use crate::hook_edit_owners::{
    ClaimSpent,
    pause::{self, Point},
};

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

/// More than the claim budget, and less than any other limit on the settlement's path.
const PAST_THE_CLAIM_BUDGET: Duration = Duration::from_secs(1);

/// Moves the runtime clock, which the transaction's deadline checks read, past the claim budget,
/// and leaves the wall clock, which the claim loop reads, where it is. The budget then runs out
/// inside a try, at its first check, as when a loaded host stalls a try.
async fn spend_the_claim_budget_inside_a_try() {
    tokio::time::pause();
    tokio::time::advance(PAST_THE_CLAIM_BUDGET).await;
    tokio::time::resume();
}

/// Runs `settle` with its claim scope parked after `phase`'s round trip until the claim budget is
/// spent, so the try refuses at its next deadline check with nothing in flight. Answers whether
/// the scope parked, and the settlement's result.
async fn settle_parked_at(
    phase: Phase,
    settle: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<(bool, anyhow::Result<()>)> {
    let (gate, park::Handle { parked, release }) = park::arm(phase);
    let drive = async {
        let reached = parked.await.is_ok();
        if reached {
            tokio::time::sleep(PAST_THE_CLAIM_BUDGET).await;
        }
        drop(release);
        reached
    };
    let (settled, reached) = tokio::time::timeout(HUNG, async {
        tokio::join!(park::scope(gate, settle), drive)
    })
    .await
    .context("the settlement waited")?;
    Ok((reached, settled))
}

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
        assert!(
            stored[ledger][&task].is_null(),
            "{ledger}: {}",
            stored[ledger]
        );
    }
    assert_eq!(
        stored["session_unclaimed_edits"][root]["ours.rs"],
        json!({"digest": blob("shell output"), "edited_at": 150.0})
    );
    assert!(
        stored["worktree_shell_calls"].is_null(),
        "{}",
        stored["worktree_shell_calls"]
    );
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

/// A claim budget that runs out inside a try means what one that runs out between tries means:
/// the edit loses its task, and the settlement still completes.
#[tokio::test]
async fn a_claim_budget_spent_inside_a_try_records_the_edit_unclaimed() -> anyhow::Result<()> {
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

    spend_the_claim_budget_inside_a_try().await;
    let settled = tokio::time::timeout(
        HUNG,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await
    .context("the settlement waited")?;

    // The release is still open here.
    let stored = fixture.variables(OWNER).await?;
    release.commit().await?;
    settled.context("the settlement failed when its claim budget ran out inside a try")?;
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
                        claim: true,
                        cutoff: None,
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

/// `SKIP LOCKED` skips a locked row, but still waits for a locked table, until the claim budget
/// cancels it on the server. The edit then loses its task, and is still recorded.
#[tokio::test]
async fn a_claim_query_that_cannot_run_records_the_edit_unclaimed() -> anyhow::Result<()> {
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
    let before = had_edits().await?;
    let mut client = fixture.pool.get().await?;
    let blocker = client.transaction().await?;
    blocker
        .batch_execute("LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
        .await?;

    let settled = tokio::time::timeout(
        HUNG,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await
    .context("the settlement waited for the table")?;

    // The table is still locked here.
    let stored = fixture.variables(OWNER).await?;
    let after = had_edits().await?;
    blocker.rollback().await?;
    settled.context("the settlement failed when the claim query could not run")?;
    assert_unclaimed(&stored, fixture.root()?);
    assert_eq!(after, before, "the flag needs a read of the locked table");
    Ok(())
}

/// The claim budget runs out while the first query's read of the timeouts in force is answered.
#[tokio::test]
async fn a_claim_budget_spent_during_the_timeout_read_records_the_edit_unclaimed()
-> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);

    let (parked, settled) = settle_parked_at(
        Phase::Save,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await?;

    assert!(parked, "the claim scope never read the timeouts in force");
    settled.context("the settlement failed when its claim budget ran out after the read")?;
    assert_unclaimed(&fixture.variables(OWNER).await?, fixture.root()?);
    Ok(())
}

/// The claim budget runs out while a claim query's bounds and parse are answered.
#[tokio::test]
async fn a_claim_budget_spent_during_the_parse_records_the_edit_unclaimed() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);

    let (parked, settled) = settle_parked_at(
        Phase::Prepare,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await?;

    assert!(parked, "the claim scope never parsed a claim query");
    settled.context("the settlement failed when its claim budget ran out after the parse")?;
    assert_unclaimed(&fixture.variables(OWNER).await?, fixture.root()?);
    Ok(())
}

/// The task ledger, failing each record with an error that is not the claim budget's.
struct RefusingLedger {
    records: AtomicUsize,
}

impl ShellWriteLedger for &RefusingLedger {
    async fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        locked_claims: Option<&BTreeSet<String>>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        LaneShellLedger
            .claimed_paths(txn, checkout, locked_claims)
            .await
    }

    async fn held_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        paths: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        LaneShellLedger.held_paths(txn, checkout, paths).await
    }

    async fn record(&self, _: &Transaction<'_>, _: ShellEdits<'_>) -> anyhow::Result<()> {
        self.records.fetch_add(1, Ordering::Relaxed);
        Err(TransactionError::Aborted.into())
    }
}

/// Only the claim budget earns a second settlement; any other failure ends it once.
#[tokio::test]
async fn a_settlement_that_fails_for_another_reason_is_not_retried() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let ledger = RefusingLedger {
        records: AtomicUsize::new(0),
    };
    let receipts = ShellReceiptOwner::new(Arc::clone(&fixture.pool), &ledger, LOCAL, MACHINE);
    let before = fixture.variables(OWNER).await?;

    let settled = tokio::time::timeout(
        HUNG,
        receipts.record_worktree_shell_writes(&event, &OWNER, None),
    )
    .await
    .context("the settlement waited")?;

    let error = settled.expect_err("the refused record settled");
    assert!(
        matches!(error.downcast_ref(), Some(TransactionError::Aborted)),
        "{error:#}"
    );
    assert_eq!(ledger.records.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.variables(OWNER).await?, before);
    Ok(())
}

/// Two settlements of one call record its edit once.
#[tokio::test]
async fn two_settlements_of_one_call_record_its_edit_once() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let lanes = lanes(&fixture, None);
    let event = written_call(&fixture, &lanes).await?;
    let receipts = receipts(&lanes, LOCAL);

    let (first, second) = tokio::time::timeout(HUNG, async {
        tokio::join!(
            receipts.record_worktree_shell_writes(&event, &OWNER, None),
            receipts.record_worktree_shell_writes(&event, &OWNER, None),
        )
    })
    .await
    .context("the settlements waited")?;

    first?;
    second?;
    let stored = fixture.variables(OWNER).await?;
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"]),
        "{}",
        stored["task_edited_files"]
    );
    assert!(
        stored["worktree_shell_calls"].is_null(),
        "{}",
        stored["worktree_shell_calls"]
    );
    Ok(())
}

/// The task ledger, failing its first record as a spent claim budget does and recording after.
struct SpentOnce {
    records: AtomicUsize,
}

impl ShellWriteLedger for &SpentOnce {
    async fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        locked_claims: Option<&BTreeSet<String>>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        LaneShellLedger
            .claimed_paths(txn, checkout, locked_claims)
            .await
    }

    async fn held_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        paths: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        LaneShellLedger.held_paths(txn, checkout, paths).await
    }

    async fn record(&self, txn: &Transaction<'_>, edits: ShellEdits<'_>) -> anyhow::Result<()> {
        if self.records.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(ClaimSpent.into());
        }
        LaneShellLedger.record(txn, edits).await
    }
}

/// Settles [`written_call`] through [`SpentOnce`], and runs `change` on a connection of its own
/// while the settlement is parked at `point`. Answers the records made, and the result.
async fn settle_spent_once(
    fixture: &Fixture,
    point: Point,
    change: Option<&str>,
) -> anyhow::Result<(usize, anyhow::Result<()>)> {
    let lanes = lanes(fixture, None);
    let event = written_call(fixture, &lanes).await?;
    let ledger = SpentOnce {
        records: AtomicUsize::new(0),
    };
    let receipts = ShellReceiptOwner::new(Arc::clone(&fixture.pool), &ledger, LOCAL, MACHINE);
    let during = async {
        if let Some(change) = change {
            let change = change.replace("$session", &OWNER.to_string());
            fixture.pool.get().await?.batch_execute(&change).await?;
        }
        Ok(())
    };
    let settle = receipts.record_worktree_shell_writes(&event, &OWNER, None);
    let (parked, settled) = tokio::time::timeout(HUNG, pause::while_parked(point, settle, during))
        .await
        .context("the settlement waited")??;
    anyhow::ensure!(parked, "the settlement never reached {point:?}");
    Ok((ledger.records.load(Ordering::Relaxed), settled))
}

/// The stored receipt of [`written_call`].
fn receipt(stored: &Value) -> &Value {
    &stored["worktree_shell_calls"][CALL]
}

const REREGISTER: &str = "UPDATE session_variables SET variables = jsonb_set(variables,
     '{worktree_shell_calls,call-1,registration}', to_jsonb(gen_random_uuid()::text))
     WHERE session_id = '$session'";

/// A spent claim budget earns the settlement one rerun, which records the edit unclaimed.
#[tokio::test]
async fn a_spent_claim_budget_reruns_the_settlement_once_unclaimed() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let (records, settled) = settle_spent_once(&fixture, Point::Rerun, None).await?;

    settled.context("the rerun failed")?;
    assert_eq!(records, 2);
    assert_unclaimed(&fixture.variables(OWNER).await?, fixture.root()?);
    Ok(())
}

/// A receipt registered again before the rerun belongs to a later call, so the rerun settles
/// nothing and leaves it waiting.
#[tokio::test]
async fn a_rerun_settles_nothing_for_a_receipt_registered_again() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let (records, settled) = settle_spent_once(&fixture, Point::Rerun, Some(REREGISTER)).await?;

    settled.context("the rerun failed")?;
    assert_eq!(records, 1);
    let stored = fixture.variables(OWNER).await?;
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(receipt(&stored).is_object(), "{stored}");
    Ok(())
}

/// The rerun is bound to the registration read before the scan, so a receipt registered again
/// during the scan is never settled by it.
#[tokio::test]
async fn a_receipt_registered_again_during_the_scan_gets_no_rerun() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let (records, settled) = settle_spent_once(&fixture, Point::Scanned, Some(REREGISTER)).await?;

    settled.context("the rerun failed")?;
    assert_eq!(records, 1);
    let stored = fixture.variables(OWNER).await?;
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(receipt(&stored).is_object(), "{stored}");
    Ok(())
}

/// A receipt settled by someone else before the rerun is not settled again.
#[tokio::test]
async fn a_rerun_settles_nothing_for_a_receipt_already_gone() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let consume = "UPDATE session_variables
         SET variables = variables #- '{worktree_shell_calls,call-1}'
         WHERE session_id = '$session'";
    let (records, settled) = settle_spent_once(&fixture, Point::Rerun, Some(consume)).await?;

    settled.context("the rerun failed")?;
    assert_eq!(records, 1);
    let stored = fixture.variables(OWNER).await?;
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(stored["session_edited_files"].is_null(), "{stored}");
    Ok(())
}

/// The rerun reads the receipt again, so an overlap marked since the first attempt still keeps
/// the edit out of every ledger.
#[tokio::test]
async fn a_rerun_honours_an_overlap_marked_before_it() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let overlap = "UPDATE session_variables SET variables = jsonb_set(variables,
         '{worktree_shell_calls,call-1,overlapped}', 'true')
         WHERE session_id = '$session'";
    let (records, settled) = settle_spent_once(&fixture, Point::Rerun, Some(overlap)).await?;

    settled.context("the rerun failed")?;
    assert_eq!(records, 1);
    let stored = fixture.variables(OWNER).await?;
    assert_eq!(
        stored["worktree_shell_overlaps"][fixture.root()?],
        json!(["ours.rs"])
    );
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(stored["worktree_shell_calls"].is_null(), "{stored}");
    Ok(())
}

/// A checkout no longer registered when the rerun starts is never settled by it. The rerun fails, so
/// that the hook's replay ends the call and says that nothing is credited.
#[tokio::test]
async fn a_rerun_settles_nothing_in_a_checkout_no_longer_registered() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let unregister = "DELETE FROM project_checkouts";
    let (records, settled) = settle_spent_once(&fixture, Point::Rerun, Some(unregister)).await?;

    let error = settled.expect_err("the rerun settles nothing");
    assert!(
        format!("{error:#}").contains("left the project"),
        "{error:#}"
    );
    assert_eq!(records, 1);
    let stored = fixture.variables(OWNER).await?;
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    assert!(receipt(&stored).is_object(), "{stored}");
    Ok(())
}
