use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{LockTarget, Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use serde_json::{Map, Value};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_postgres::{Client, Transaction, error::SqlState};
use uuid::Uuid;

use super::{DeleteMode, DeleteOutcomeKind, TaskDelete, WriteWithCloseError, delete_claimed};
use crate::close::{CloseRefusal, CloseRequest, Closed, close_task};
use crate::closure::{ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot};
use crate::commits::test_support::{
    BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, PROJECT, ROOT, with_database_url,
};
use crate::write::claims::{AgentTaskClaimMutation, Claim, ClaimMode, ClaimPath, claim_task};
use crate::write::create::{Extras, NewTask, TaskSeqAllocation, checked, create_in, lock_existing};
use crate::write::dependencies::TaskDependencyMutation;
use crate::write::update::{TaskPatch, UpdateCheck, update_checked};
use crate::write::{GRAPH_RETRY, WriteError};

const LIMIT: Duration = Duration::from_secs(8);
const FENCE: &str = "native-lock-order-test";
const MACHINE: Uuid = Uuid::from_u128(2701);
const HOLDER: &str = "53000000-0000-4000-8000-000000000002";
const LATE_CHILD: &str = "20000000-0000-0000-0000-000000000007";
const CREATE_GATE: &str = "20000000-0000-0000-0000-000000000008";

fn with_lock_fixture(test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "WITH owner AS (
                     INSERT INTO users (id, email, name, password_hash)
                     VALUES (gen_random_uuid(), 'lock-order@example.invalid', 'Fixture', 'unused')
                     RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id) SELECT $1, id FROM owner",
                &[&MACHINE],
            )
            .await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1::text::uuid, 'holder', $2, 'codex', $3::text::uuid, 'active')",
                &[&HOLDER, &MACHINE, &PROJECT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&FENCE],
            )
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-lock-order-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(client, pool).await
    })
}

struct GatedEvaluator {
    pause_on: usize,
    calls: AtomicUsize,
    paused: Notify,
    resume: Notify,
}

impl GatedEvaluator {
    fn new(pause_on: usize) -> Self {
        Self {
            pause_on,
            calls: AtomicUsize::new(0),
            paused: Notify::new(),
            resume: Notify::new(),
        }
    }
}

impl ClosureEvaluator for GatedEvaluator {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::Relaxed) + 1 == self.pause_on {
                self.paused.notify_one();
                self.resume.notified().await;
            }
            Ok(ClosureDecision {
                allowed: true,
                blockers: Vec::new(),
                policy_revision: "policy".into(),
                snapshot_revision: "snapshot".into(),
            })
        })
    }
}

async fn waiter(tx: &Transaction<'_>, blocker: i32) -> Result<i32> {
    loop {
        if let Some(row) = tx
            .query_opt(
                "SELECT DISTINCT pid FROM pg_locks
                 WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid))",
                &[&blocker],
            )
            .await?
        {
            return Ok(row.get(0));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn write_state<T>(write: Result<T, WriteError>) -> Result<Option<SqlState>> {
    match write {
        Ok(_) => Ok(None),
        Err(WriteError::Transaction(TransactionError::Server(error))) if error.code().is_some() => {
            Ok(error.code().cloned())
        }
        Err(other) => Err(other.into()),
    }
}

fn close_state(close: Result<Closed, CloseRefusal>) -> Result<Option<SqlState>> {
    match close {
        Ok(_) => Ok(None),
        Err(CloseRefusal::Transaction(TransactionError::Server(error)))
            if error.code().is_some() =>
        {
            Ok(error.code().cloned())
        }
        Err(other) => Err(other.into()),
    }
}

async fn gate_holder_variables(gate: &Transaction<'_>) -> Result<i32> {
    let holder = HOLDER.parse()?;
    for key in advisory_lock_keys(&SessionVariableMutation { session_id: holder }) {
        gate.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
            .await?;
    }
    Ok(gate.query_one("SELECT pg_backend_pid()", &[]).await?.get(0))
}

fn claim_as_holder(task_id: &str) -> Claim<'_> {
    Claim {
        task_id,
        session_id: HOLDER,
        mode: ClaimMode::Guarded,
        path: ClaimPath::Http,
        handed: false,
    }
}

fn close_child_as_holder() -> CloseRequest {
    CloseRequest {
        task_id: CHILD.into(),
        session_id: Some(HOLDER.into()),
        reason: "Finished fixture task".into(),
        facts: Map::new(),
        prospective_commits: None,
        expected_closure_revision: None,
    }
}

fn cascade_root_as_holder() -> Result<TaskDelete> {
    Ok(TaskDelete {
        project_id: PROJECT.parse()?,
        task_id: ROOT.parse()?,
        caller: Some(HOLDER.parse()?),
        mode: DeleteMode {
            cascade: true,
            unlink: false,
        },
        current_machine: MACHINE,
    })
}

async fn create_with_existing(pool: &Pool, first: &str) -> Result<String, WriteError> {
    let task = NewTask {
        project_id: PROJECT.into(),
        title: "Created under contested parent".into(),
        description: None,
        parent_task_id: Some(ROOT.into()),
        priority: 2,
        task_type: "task".into(),
        labels: None,
        category: None,
        validation_criteria: None,
        implementation_domain: None,
    };
    let checked = checked(&task)?;
    let references = [first.into(), CREATE_GATE.into(), ROOT.into()];
    pool.transaction(Some(&TaskSeqAllocation(PROJECT)), async |tx| {
        // Use create's real lock and insert paths with already-resolved references.
        tx.acquire_lock(&TaskDependencyMutation).await?;
        lock_existing(tx, &references).await?;
        Ok(create_in(tx, &task, &checked, &Extras::default()).await?.id)
    })
    .await
}

async fn race_with_create<T>(
    client: &mut Client,
    pool: &Pool,
    first: &str,
    mutation: impl Future<Output = T>,
) -> Result<(Result<String, WriteError>, T)> {
    client
        .execute(
            "INSERT INTO tasks (id, project_id, parent_task_id, title, seq_num, path_cache)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, 'create gate', 6, '3.6')",
            &[&CREATE_GATE, &PROJECT, &BLOCKED],
        )
        .await?;
    let gate = client.transaction().await?;
    let gate_pid: i32 = gate
        .query_one(
            "SELECT pg_backend_pid() FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&CREATE_GATE],
        )
        .await?
        .get(0);
    let mutate = async {
        let create_pid = waiter(&gate, gate_pid).await?;
        let release = async {
            waiter(&gate, create_pid).await?;
            gate.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, released) = tokio::join!(mutation, release);
        released?;
        Ok::<_, anyhow::Error>(result)
    };
    let (created, mutated) = tokio::time::timeout(LIMIT, async {
        tokio::join!(create_with_existing(pool, first), mutate)
    })
    .await
    .context("create and its competing task mutation did not finish")?;
    Ok((created, mutated?))
}

fn close_races_ancestor_claim(
    pause_on: usize,
    claim_first: bool,
    assert_sqlstates: impl FnOnce([Option<SqlState>; 2]),
) -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        // Replay takes a shared lock on this existing row. A claim updates it after
        // taking the ancestor task row and its session variable key.
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, '{}'::jsonb)",
                &[&HOLDER],
            )
            .await?;
        let evaluator = GatedEvaluator::new(pause_on);
        let request = close_child_as_holder();
        let claim = Claim {
            path: ClaimPath::Agent,
            ..claim_as_holder(ROOT)
        };
        let gate = client.transaction().await?;
        let gate_pid = gate_holder_variables(&gate).await?;
        let start_close = Notify::new();
        let start_key = if claim_first {
            let key = AgentTaskClaimMutation(HOLDER)
                .keys()
                .into_iter()
                .next()
                .context("agent claim is missing its first lock key")?;
            // Hold the claim before it takes the ancestor row. A session-level lock
            // lets this fixture release the admission key while keeping the variable gate.
            gate.execute("SELECT pg_advisory_lock(hashtext($1))", &[&key])
                .await?;
            Some(key)
        } else {
            None
        };
        let close = async {
            if claim_first {
                start_close.notified().await;
            }
            close_task(&pool, &request, &evaluator).await
        };
        let claim_then_resume = async {
            if !claim_first {
                evaluator.paused.notified().await;
            }
            let release = async {
                if let Some(key) = start_key {
                    waiter(&gate, gate_pid).await?;
                    start_close.notify_one();
                    evaluator.paused.notified().await;
                    let unlocked: bool = gate
                        .query_one("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
                        .await?
                        .get(0);
                    anyhow::ensure!(unlocked);
                }
                // At this point the claim holds the ancestor task row. Resume the
                // close and prove that replay is blocked on that same backend.
                let claim_pid = waiter(&gate, gate_pid).await?;
                evaluator.resume.notify_one();
                let close_pid = waiter(&gate, claim_pid).await?;
                anyhow::ensure!(close_pid != gate_pid && close_pid != claim_pid);
                gate.commit().await?;
                Ok::<_, anyhow::Error>(())
            };
            let (claim, released) = tokio::join!(claim_task(&pool, &claim), release);
            released?;
            Ok::<_, anyhow::Error>(claim)
        };
        let (close, claim) =
            tokio::time::timeout(LIMIT, async { tokio::join!(close, claim_then_resume) })
                .await
                .context("close and ancestor claim did not finish")?;
        assert_sqlstates([close_state(close)?, write_state(claim?)?]);
        let leaf = client
            .query_one(
                "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        assert!(leaf.get::<_, bool>(0));
        if pause_on == 2 {
            let ancestor = client
                .query_one(
                    "SELECT closed_at IS NULL, claimed_by_session_id::text
                     FROM tasks WHERE id = $1::text::uuid",
                    &[&ROOT],
                )
                .await?;
            assert!(ancestor.get::<_, bool>(0));
            assert_eq!(ancestor.get::<_, String>(1), HOLDER);
        }
        Ok(())
    })
}

#[test]
fn prospective_close_and_ancestor_claim_use_one_task_row_order() -> Result<()> {
    close_races_ancestor_claim(1, false, |states| {
        assert_eq!(states, [None, None], "[prospective close, claim] SQLSTATE");
    })
}

#[test]
fn ancestor_claim_can_start_before_prospective_close() -> Result<()> {
    close_races_ancestor_claim(1, true, |states| {
        assert_eq!(states, [None, None], "[prospective close, claim] SQLSTATE");
    })
}

#[test]
fn final_close_and_ancestor_claim_use_one_task_row_order() -> Result<()> {
    close_races_ancestor_claim(2, false, |states| {
        assert_eq!(states, [None, None], "[final close, claim] SQLSTATE");
    })
}

#[test]
fn ancestor_claim_can_start_before_final_close() -> Result<()> {
    close_races_ancestor_claim(2, true, |states| {
        assert_eq!(states, [None, None], "[final close, claim] SQLSTATE");
    })
}

#[test]
fn explicit_close_still_refuses_a_busy_child_snapshot() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let gate = client.transaction().await?;
        gate.query_one(
            "SELECT id FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&CHILD],
        )
        .await?;
        let request = CloseRequest {
            task_id: ROOT.into(),
            ..close_child_as_holder()
        };
        let evaluator = GatedEvaluator::new(0);
        let outcome = tokio::time::timeout(LIMIT, close_task(&pool, &request, &evaluator))
            .await
            .context("close waited for a child in the policy snapshot")?;
        assert!(matches!(outcome, Err(CloseRefusal::Stale(task)) if task == ROOT));
        assert_eq!(evaluator.calls.load(Ordering::Relaxed), 0);
        gate.rollback().await?;
        let row = client
            .query_one(
                "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        assert!(row.get::<_, bool>(0));
        Ok(())
    })
}

#[test]
fn closing_the_last_child_still_waits_for_a_busy_ancestor() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let gate = client.transaction().await?;
        let gate_pid: i32 = gate
            .query_one(
                "SELECT pg_backend_pid() FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&ROOT],
            )
            .await?
            .get(0);
        let request = close_child_as_holder();
        let evaluator = GatedEvaluator::new(0);
        let release = async {
            waiter(&gate, gate_pid).await?;
            assert_eq!(evaluator.calls.load(Ordering::Relaxed), 1);
            gate.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        let (closed, released) = tokio::time::timeout(LIMIT, async {
            tokio::join!(close_task(&pool, &request, &evaluator), release)
        })
        .await
        .context("last-child close did not finish after ancestor lock was released")?;
        released?;
        assert_eq!(closed?.closed_ancestors, [ROOT]);
        Ok(())
    })
}

#[test]
fn reparent_and_descendant_claim_use_one_task_row_order() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let gate = client.transaction().await?;
        let gate_pid = gate_holder_variables(&gate).await?;
        let claim = claim_as_holder(CHILD);
        let patch = TaskPatch {
            parent_task_id: Some(Some(BLOCKER.into())),
            ..TaskPatch::default()
        };
        let check = UpdateCheck {
            session: Some(HOLDER.parse()?),
            ..UpdateCheck::default()
        };
        let move_after_claim = async {
            let claim_pid = waiter(&gate, gate_pid).await?;
            let release = async {
                waiter(&gate, claim_pid).await?;
                gate.commit().await?;
                Ok::<_, anyhow::Error>(())
            };
            let (updated, released) =
                tokio::join!(update_checked(&pool, ROOT, &patch, &check), release);
            released?;
            Ok::<_, anyhow::Error>(updated)
        };
        let (claim, updated) = tokio::time::timeout(LIMIT, async {
            tokio::join!(claim_task(&pool, &claim), move_after_claim)
        })
        .await
        .context("reparent and descendant claim did not finish")?;
        let states = [write_state(updated?)?, write_state(claim)?];
        assert_eq!(states, [None, None], "[reparent, claim] SQLSTATE");
        let rows = client
            .query_one(
                "SELECT t.parent_task_id::text, c.path_cache, c.claimed_by_session_id::text
                 FROM tasks t JOIN tasks c ON c.parent_task_id = t.id
                 WHERE t.id = $1::text::uuid AND c.id = $2::text::uuid",
                &[&ROOT, &CHILD],
            )
            .await?;
        assert_eq!(rows.get::<_, String>(0), BLOCKER);
        assert_eq!(rows.get::<_, String>(1), "5.1.2");
        assert_eq!(rows.get::<_, String>(2), HOLDER);
        Ok(())
    })
}

#[test]
fn only_one_inverted_reparent_can_commit() -> Result<()> {
    with_lock_fixture(async |client, pool| {
        let under_blocker = TaskPatch {
            parent_task_id: Some(Some(BLOCKER.into())),
            ..TaskPatch::default()
        };
        let under_root = TaskPatch {
            parent_task_id: Some(Some(ROOT.into())),
            ..TaskPatch::default()
        };
        let check = UpdateCheck::default();
        let (root, blocker) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                update_checked(&pool, ROOT, &under_blocker, &check),
                update_checked(&pool, BLOCKER, &under_root, &check)
            )
        })
        .await
        .context("inverted reparenting did not finish")?;
        let (moved, parent) = match (root, blocker) {
            (Ok(_), Err(WriteError::Invalid(_))) => (ROOT, BLOCKER),
            (Err(WriteError::Invalid(_)), Ok(_)) => (BLOCKER, ROOT),
            _ => anyhow::bail!("expected exactly one reparent to commit"),
        };
        let row = client
            .query_one(
                "SELECT child.parent_task_id::text, parent.parent_task_id::text
                 FROM tasks child JOIN tasks parent ON parent.id = child.parent_task_id
                 WHERE child.id = $1::text::uuid",
                &[&moved],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), parent);
        assert_eq!(row.get::<_, Option<String>>(1), None);
        Ok(())
    })
}

#[test]
fn reparent_and_create_lock_the_deeper_destination_before_the_root() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let patch = TaskPatch {
            parent_task_id: Some(Some(BLOCKED_CHILD.into())),
            ..TaskPatch::default()
        };
        let check = UpdateCheck::default();
        let (created, updated) = race_with_create(
            &mut client,
            &pool,
            BLOCKED_CHILD,
            update_checked(&pool, ROOT, &patch, &check),
        )
        .await?;
        let id = created.as_ref().ok().cloned();
        let states = [write_state(created)?, write_state(updated)?];
        assert_eq!(states, [None, None], "[create, reparent] SQLSTATE");
        let row = client
            .query_one(
                "SELECT parent.parent_task_id::text, child.path_cache
                 FROM tasks child JOIN tasks parent ON parent.id = child.parent_task_id
                 WHERE child.id = $1::text::uuid AND parent.id = $2::text::uuid",
                &[&id, &ROOT],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), BLOCKED_CHILD);
        assert_eq!(row.get::<_, String>(1), "3.4.1.7");
        Ok(())
    })
}

#[test]
fn claimed_cascade_and_final_close_use_one_task_row_order() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid
                 WHERE id IN ($2::text::uuid, $3::text::uuid)",
                &[&HOLDER, &ROOT, &CHILD],
            )
            .await?;
        let gate = client.transaction().await?;
        let request = close_child_as_holder();
        let evaluator = GatedEvaluator::new(2);
        let delete = cascade_root_as_holder()?;
        let delete_after_close = async {
            evaluator.paused.notified().await;
            let gate_pid: i32 = gate
                .query_one(
                    "SELECT pg_backend_pid() FROM sessions WHERE id = $1::text::uuid FOR UPDATE",
                    &[&HOLDER],
                )
                .await?
                .get(0);
            evaluator.resume.notify_one();
            let close_pid = waiter(&gate, gate_pid).await?;
            let release = async {
                waiter(&gate, close_pid).await?;
                gate.commit().await?;
                Ok::<_, anyhow::Error>(())
            };
            let (deleted, released) =
                tokio::join!(delete_claimed(&pool, &delete, &evaluator), release);
            released?;
            Ok::<_, anyhow::Error>(deleted)
        };
        let (close, deleted) = tokio::time::timeout(LIMIT, async {
            tokio::join!(close_task(&pool, &request, &evaluator), delete_after_close)
        })
        .await
        .context("claimed cascade and close did not finish")?;
        let delete_state = match deleted? {
            Ok((outcome, vacated)) => {
                assert!(matches!(outcome.kind, DeleteOutcomeKind::Deleted));
                assert!(vacated.is_none());
                None
            }
            Err(WriteWithCloseError::Write(error)) => write_state::<()>(Err(error))?,
            Err(other) => return Err(other.into()),
        };
        let states = [close_state(close)?, delete_state];
        assert_eq!(states, [None, None], "[close, claimed cascade] SQLSTATE");
        let row = client
            .query_one(
                "SELECT count(*) FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid)",
                &[&ROOT, &CHILD],
            )
            .await?;
        assert_eq!(row.get::<_, i64>(0), 0);
        Ok(())
    })
}

#[test]
fn claimed_cascade_catches_a_child_committed_during_row_admission() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let child_ready = Notify::new();
        let (observe, mut retries) = mpsc::channel::<oneshot::Sender<()>>(1);
        let delete = cascade_root_as_holder()?;
        let evaluator = GatedEvaluator::new(0);
        let release = async {
            let gate = pending_child(&mut client, LATE_CHILD, 6).await?;
            child_ready.notify_one();
            release_child(gate).await?;
            let resume = retries.recv().await.context("cascade did not retry")?;
            // The first attempt must release every old row before reading the wider set.
            let verify = client.transaction().await?;
            verify
                .query_one(
                    "SELECT id FROM tasks WHERE id = $1::text::uuid FOR UPDATE NOWAIT",
                    &[&CHILD],
                )
                .await?;
            verify.rollback().await?;
            resume
                .send(())
                .map_err(|_| anyhow::anyhow!("cascade retry stopped"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (deleted, released) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                GRAPH_RETRY.scope(observe, async {
                    child_ready.notified().await;
                    delete_claimed(&pool, &delete, &evaluator).await
                }),
                release
            )
        })
        .await
        .context("claimed cascade and late child did not finish")?;
        released?;
        let (outcome, vacated) = deleted?;
        assert!(matches!(outcome.kind, DeleteOutcomeKind::Deleted));
        assert!(vacated.is_none());
        let remaining = client
            .query_one(
                "SELECT count(*) FROM tasks
                 WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
                &[&ROOT, &CHILD, &LATE_CHILD],
            )
            .await?;
        assert_eq!(remaining.get::<_, i64>(0), 0);
        assert!(
            retries.try_recv().is_err(),
            "the cascade needed more than one retry"
        );
        Ok(())
    })
}

async fn pending_child<'a>(client: &'a mut Client, id: &str, seq: i32) -> Result<Transaction<'a>> {
    let gate = client.transaction().await?;
    // The foreign key locks the parent before the child becomes visible to another transaction.
    gate.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, seq_num, path_cache)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, 'late child', $4, $5)",
        &[&id, &PROJECT, &CHILD, &seq, &format!("1.2.{seq}")],
    )
    .await?;
    Ok(gate)
}

async fn release_child(gate: Transaction<'_>) -> Result<()> {
    let pid: i32 = gate.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    waiter(&gate, pid).await?;
    gate.commit().await?;
    Ok(())
}

#[test]
fn reparent_retries_with_the_child_committed_during_row_admission() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let gate = pending_child(&mut client, LATE_CHILD, 6).await?;
        let (observe, mut retries) = mpsc::channel::<oneshot::Sender<()>>(1);
        let patch = TaskPatch {
            parent_task_id: Some(Some(BLOCKED_CHILD.into())),
            ..TaskPatch::default()
        };
        let check = UpdateCheck::default();
        let release = async {
            release_child(gate).await?;
            let resume = retries.recv().await.context("reparent did not retry")?;
            resume
                .send(())
                .map_err(|_| anyhow::anyhow!("reparent retry stopped"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (updated, released) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                GRAPH_RETRY.scope(observe, update_checked(&pool, ROOT, &patch, &check)),
                release
            )
        })
        .await?;
        released?;
        updated?;
        assert!(
            retries.try_recv().is_err(),
            "the reparent needed more than one retry"
        );
        let row = client
            .query_one(
                "SELECT parent_task_id::text, path_cache FROM tasks WHERE id = $1::text::uuid",
                &[&LATE_CHILD],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), CHILD);
        assert_eq!(row.get::<_, String>(1), "3.4.1.2.6");
        Ok(())
    })
}

#[test]
fn cascade_graph_retry_exhaustion_keeps_every_task() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let child_ready = Notify::new();
        let (observe, mut retries) = mpsc::channel::<oneshot::Sender<()>>(1);
        let delete = cascade_root_as_holder()?;
        let evaluator = GatedEvaluator::new(0);
        let arrivals = async {
            let first = pending_child(&mut client, LATE_CHILD, 6).await?;
            child_ready.notify_one();
            release_child(first).await?;
            for seq in [61, 62] {
                let resume = retries
                    .recv()
                    .await
                    .context("cascade exhausted too early")?;
                let child = Uuid::new_v4().to_string();
                let gate = pending_child(&mut client, &child, seq).await?;
                resume
                    .send(())
                    .map_err(|_| anyhow::anyhow!("cascade retry stopped"))?;
                release_child(gate).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (deleted, arrivals) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                GRAPH_RETRY.scope(observe, async {
                    child_ready.notified().await;
                    delete_claimed(&pool, &delete, &evaluator).await
                }),
                arrivals
            )
        })
        .await?;
        arrivals?;
        assert!(
            matches!(deleted, Err(WriteWithCloseError::Write(WriteError::Invalid(message))) if message == super::GRAPH_CHANGED)
        );
        let remaining = client
            .query_one(
                "SELECT count(*) FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid)
               OR parent_task_id = $2::text::uuid",
                &[&ROOT, &CHILD],
            )
            .await?;
        assert_eq!(remaining.get::<_, i64>(0), 5);
        Ok(())
    })
}

fn cascade_rejects_changed_fence(revoke: bool, verify: impl FnOnce(StaleAuthority)) -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let child_ready = Notify::new();
        let (observe, mut retries) = mpsc::channel::<oneshot::Sender<()>>(1);
        let delete = cascade_root_as_holder()?;
        let evaluator = GatedEvaluator::new(0);
        let change = async {
            let gate = pending_child(&mut client, LATE_CHILD, 6).await?;
            child_ready.notify_one();
            release_child(gate).await?;
            let resume = retries.recv().await.context("cascade did not retry")?;
            if revoke {
                pool.revoke_fence();
            } else {
                client.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&FENCE],
                ).await?;
                pool.rebind_fence(WriteFence::new(FENCE, 2));
            }
            resume
                .send(())
                .map_err(|_| anyhow::anyhow!("cascade retry stopped"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (deleted, changed) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                GRAPH_RETRY.scope(observe, async {
                    child_ready.notified().await;
                    delete_claimed(&pool, &delete, &evaluator).await
                }),
                change
            )
        })
        .await?;
        changed?;
        let Err(WriteWithCloseError::Write(WriteError::Transaction(TransactionError::Stale(
            stale,
        )))) = deleted
        else {
            anyhow::bail!("cascade did not refuse stale authority");
        };
        verify(stale);
        let remaining = client.query_one(
            "SELECT count(*) FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
            &[&ROOT, &CHILD, &LATE_CHILD],
        ).await?;
        assert_eq!(remaining.get::<_, i64>(0), 3);
        Ok(())
    })
}

#[test]
fn cascade_retry_refuses_a_superseded_lease() -> Result<()> {
    cascade_rejects_changed_fence(false, |stale| {
        assert_eq!(
            stale,
            StaleAuthority {
                expected: Some(1),
                found: Some(2),
            }
        );
    })
}

#[test]
fn cascade_retry_refuses_a_revoked_lease() -> Result<()> {
    cascade_rejects_changed_fence(true, |stale| {
        assert_eq!(stale, StaleAuthority::revoked());
    })
}

#[test]
fn claimed_cascade_and_create_commit_in_one_order() -> Result<()> {
    with_lock_fixture(async |mut client, pool| {
        let delete = cascade_root_as_holder()?;
        let evaluator = GatedEvaluator::new(0);
        let (created, deleted) = race_with_create(
            &mut client,
            &pool,
            CHILD,
            delete_claimed(&pool, &delete, &evaluator),
        )
        .await?;
        let id = created.as_ref().ok().cloned();
        let delete_state = match deleted {
            Ok((outcome, _)) => {
                assert!(matches!(outcome.kind, DeleteOutcomeKind::Deleted));
                None
            }
            Err(WriteWithCloseError::Write(error)) => write_state::<()>(Err(error))?,
            Err(other) => return Err(other.into()),
        };
        let states = [write_state(created)?, delete_state];
        assert_eq!(states, [None, None], "[create, claimed cascade] SQLSTATE");
        let row = client
            .query_one(
                "SELECT count(*) FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
                &[&ROOT, &CHILD, &id],
            )
            .await?;
        assert_eq!(row.get::<_, i64>(0), 0);
        Ok(())
    })
}
