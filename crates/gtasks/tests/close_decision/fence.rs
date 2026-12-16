//! The final close replay's assignment fence. A close under an assigned-only task scope decides
//! on the caller's newest active run. Its final replay upgrades the caller's held session row to
//! `FOR UPDATE NOWAIT`, locks the caller's runs `FOR SHARE NOWAIT`, and only then reads the
//! assignment it decides on. A run write that would change that answer either waits for the
//! close to commit or, when it already holds a conflicting lock, refuses the close as changed.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::envelope::{
    CloseEnvelope, ForeignClosePaths, finalize_close_envelope_with_ownership,
};
use tokio::sync::oneshot;
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use super::support::BLOCKER;
use super::{
    CALLER, CHILD, CLOSER_DEFINITION, Client, CloseRefusal, Closed, ClosureEvaluator,
    ClosureSnapshot, MACHINE, OPERATOR, Outcome, Pool, Scripted, Value, WRITE_APP, allow, closed,
    json, with_close_url,
};

/// The caller's run on the closed task.
const ASSIGNED_RUN: &str = "70000000-0000-0000-0000-000000000001";
/// A run newer than the caller's assignment.
const NEWER_RUN: &str = "70000000-0000-0000-0000-000000000002";
/// The advisory key the closing write parks on.
const BARRIER: i64 = 26_327;
type Closing<'a> = Pin<Box<dyn Future<Output = Result<Closed, CloseRefusal>> + 'a>>;

struct NoForeignPaths;

impl ForeignClosePaths for NoForeignPaths {
    fn foreign_dirty<'a>(
        &'a self,
        _owner: &'a str,
        _project: &'a str,
        _checkout: &'a Path,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Option<BTreeSet<String>>> {
        Box::pin(async { Some(BTreeSet::new()) })
    }
}

/// Allows every close. Its first evaluation reports arrival and returns only on release, so a
/// test acts between the evaluated capture and the final replay.
struct Gate(Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>);

fn gate() -> (Gate, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (arrive, arrived) = oneshot::channel();
    let (release, released) = oneshot::channel();
    (Gate(Mutex::new(Some((arrive, released)))), arrived, release)
}

impl ClosureEvaluator for Gate {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Outcome> {
        let pending = self.0.lock().unwrap().take();
        Box::pin(async move {
            if let Some((arrive, released)) = pending {
                arrive.send(()).expect("the test awaits the evaluation");
                released.await.expect("the test releases the evaluation");
            }
            Ok(allow(snapshot))
        })
    }
}

fn envelope<'a>() -> CloseEnvelope<'a> {
    CloseEnvelope {
        task_id: CHILD,
        session_id: Some(CALLER),
        machine_id: MACHINE,
        reason: "done",
        commit_sha: None,
        project_path: None,
        superseded_by: None,
        expected_closure_revision: None,
    }
}

fn closing<'a>(
    pool: &'a Pool,
    envelope: &'a CloseEnvelope<'a>,
    evaluator: &'a dyn ClosureEvaluator,
) -> Closing<'a> {
    Box::pin(finalize_close_envelope_with_ownership(
        pool,
        envelope,
        evaluator,
        None,
        &NoForeignPaths,
    ))
}

fn run(id: &str, child: &str, task: &str, status: &str, created_at: &str) -> String {
    format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, task_id,
                                 provider, prompt, status, created_at)
         VALUES ('{id}', '{MACHINE}', '{OPERATOR}', '{child}', '{task}', 'claude',
                 'Fixture prompt', '{status}', {created_at})"
    )
}

/// The caller's definition closes only its assigned task, and its run is on the leaf. The leaf
/// is detached, so no ancestor pass runs between the evaluation and the final replay.
async fn assigned_only(client: &Client) -> Result<()> {
    client
        .execute(
            "UPDATE agent_definitions SET definition_json = definition_json || $1::jsonb
             WHERE name = $2",
            &[
                &json!({"task_close_scope": {"assigned_only": true}}),
                &CLOSER_DEFINITION,
            ],
        )
        .await?;
    client
        .batch_execute(&format!(
            "UPDATE tasks SET parent_task_id = NULL WHERE id = '{CHILD}';
             {}",
            run(
                ASSIGNED_RUN,
                CALLER,
                CHILD,
                "running",
                "now() - interval '1 minute'"
            )
        ))
        .await?;
    Ok(())
}

async fn connect(url: &str) -> Result<Client> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("fence fixture connection: {error}");
        }
    });
    Ok(client)
}

fn lock_timed_out(result: &Result<(), tokio_postgres::Error>) -> bool {
    result.as_ref().err().and_then(tokio_postgres::Error::code)
        == Some(&SqlState::LOCK_NOT_AVAILABLE)
}

/// Polls `probe`, a boolean query, until it holds.
async fn until_true(client: &Client, probe: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if client.query_one(probe, &[]).await?.try_get::<_, bool>(0)? {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for {probe}"))?
}

/// Drives `pending` until `probe` holds; `pending` finishing first is an error.
async fn drive_until<F>(client: &Client, pending: &mut F, probe: &str) -> Result<()>
where
    F: Future + Unpin,
    F::Output: Debug,
{
    tokio::select! {
        output = pending => Err(anyhow!("finished before {probe}: {output:?}")),
        reached = until_true(client, probe) => reached,
    }
}

/// Whether the close pool has a backend waiting on a heavyweight lock of `event`.
fn close_waits_on(event: &str) -> String {
    format!(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
                         AND application_name = '{WRITE_APP}'
                         AND wait_event_type = 'Lock' AND wait_event = '{event}')"
    )
}

async fn until_evaluated(closing: &mut Closing<'_>, arrived: oneshot::Receiver<()>) -> Result<()> {
    tokio::select! {
        outcome = closing.as_mut() => Err(anyhow!("the close ended before its evaluation: {outcome:?}")),
        arrived = arrived => Ok(arrived?),
    }
}

/// Parks the leaf's closing write, after the final replay's deciding read, runs `write` on
/// another connection under a short lock timeout, then lets the close commit. The write must
/// wait on the fence, and the close still commits on the assignment it read.
fn write_waits_for_the_close(setup: &str, write: &str) -> Result<()> {
    with_close_url(async |client, pool, url| {
        assigned_only(&client).await?;
        client
            .batch_execute(&format!(
                r"{setup};
                CREATE FUNCTION park_close_write() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN PERFORM pg_advisory_xact_lock({BARRIER}); RETURN NEW; END;
                $$;
                CREATE TRIGGER park_close_write BEFORE UPDATE OF closed_at ON tasks
                FOR EACH ROW WHEN (OLD.id = '{CHILD}' AND NEW.closed_at IS NOT NULL)
                EXECUTE FUNCTION park_close_write();
                SELECT pg_advisory_lock({BARRIER});"
            ))
            .await?;
        let evaluator = Scripted::allowing();
        let envelope = envelope();
        let mut closing = closing(&pool, &envelope, &evaluator);
        drive_until(&client, &mut closing, &close_waits_on("advisory")).await?;
        let writer = connect(&url).await?;
        writer.batch_execute("SET lock_timeout = '300ms'").await?;
        let attempt = writer.batch_execute(write).await;
        client
            .batch_execute(&format!("SELECT pg_advisory_unlock({BARRIER})"))
            .await?;
        let outcome = closing.await;
        assert!(
            lock_timed_out(&attempt),
            "the run write must wait for the close: {attempt:?}"
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn repointing_a_newer_run_to_the_caller_waits_for_the_close() -> Result<()> {
    write_waits_for_the_close(
        &run(NEWER_RUN, OPERATOR, BLOCKER, "running", "now()"),
        &format!("UPDATE agent_runs SET child_session_id = '{CALLER}' WHERE id = '{NEWER_RUN}'"),
    )
}

#[test]
fn a_pending_run_for_another_task_waits_for_the_close() -> Result<()> {
    write_waits_for_the_close(
        "SELECT 1",
        &run(NEWER_RUN, CALLER, BLOCKER, "pending", "now()"),
    )
}

#[test]
fn a_deferred_run_insert_waits_at_commit_for_the_close() -> Result<()> {
    write_waits_for_the_close(
        "SELECT 1",
        &format!(
            "BEGIN;
             SET CONSTRAINTS agent_runs_child_session_id_fkey DEFERRED;
             {};
             COMMIT",
            run(NEWER_RUN, CALLER, BLOCKER, "running", "now()")
        ),
    )
}

#[test]
fn reviving_a_newer_inactive_run_waits_for_the_close() -> Result<()> {
    write_waits_for_the_close(
        &run(NEWER_RUN, CALLER, BLOCKER, "completed", "now()"),
        &format!("UPDATE agent_runs SET status = 'running' WHERE id = '{NEWER_RUN}'"),
    )
}

#[test]
fn an_in_flight_repoint_refuses_the_close_as_changed() -> Result<()> {
    with_close_url(async |client, pool, url| {
        assigned_only(&client).await?;
        client
            .batch_execute(&run(NEWER_RUN, OPERATOR, BLOCKER, "running", "now()"))
            .await?;
        // The open repoint holds the caller's session row KEY SHARE, which the shared capture
        // lock admits and the fence's NOWAIT upgrade does not.
        let writer = connect(&url).await?;
        writer
            .batch_execute(&format!(
                "BEGIN;
                 UPDATE agent_runs SET child_session_id = '{CALLER}' WHERE id = '{NEWER_RUN}'"
            ))
            .await?;
        let evaluator = Scripted::allowing();
        let outcome = finalize_close_envelope_with_ownership(
            &pool,
            &envelope(),
            &evaluator,
            None,
            &NoForeignPaths,
        )
        .await;
        writer.batch_execute("ROLLBACK").await?;
        match outcome {
            Err(refusal) => assert_eq!(refusal.code(), "close_state_changed", "{refusal:?}"),
            Ok(closed) => panic!("an in-flight repoint must refuse the close, closed {closed:?}"),
        }
        assert!(!closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn a_heartbeat_in_flight_before_the_share_lock_delays_the_close() -> Result<()> {
    with_close_url(async |client, pool, url| {
        assigned_only(&client).await?;
        let (evaluator, arrived, release) = gate();
        let envelope = envelope();
        let mut closing = closing(&pool, &envelope, &evaluator);
        until_evaluated(&mut closing, arrived).await?;
        let heartbeat = connect(&url).await?;
        heartbeat
            .batch_execute(&format!(
                "BEGIN; UPDATE sessions SET last_activity = now() WHERE id = '{CALLER}'"
            ))
            .await?;
        release
            .send(())
            .map_err(|()| anyhow!("the close left its evaluation"))?;
        // The capture's blocking share lock waits out the heartbeat; the upgrade then finds
        // no conflict.
        drive_until(&client, &mut closing, &close_waits_on("transactionid")).await?;
        heartbeat.batch_execute("COMMIT").await?;
        let outcome = closing.await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn a_heartbeat_queued_after_the_share_lock_admits_the_upgrade() -> Result<()> {
    with_close_url(async |client, pool, url| {
        assigned_only(&client).await?;
        let (evaluator, arrived, release) = gate();
        let envelope = envelope();
        let mut closing = closing(&pool, &envelope, &evaluator);
        until_evaluated(&mut closing, arrived).await?;
        // The capture takes its definition table locks after the session share lock, so this
        // parks the final capture holding that share lock.
        let blocker = connect(&url).await?;
        blocker
            .batch_execute("BEGIN; LOCK TABLE rule_definitions IN ROW EXCLUSIVE MODE")
            .await?;
        release
            .send(())
            .map_err(|()| anyhow!("the close left its evaluation"))?;
        drive_until(&client, &mut closing, &close_waits_on("relation")).await?;
        let heartbeat = connect(&url).await?;
        let pid: i32 = heartbeat
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .try_get(0)?;
        let beat_sql = format!("UPDATE sessions SET last_activity = now() WHERE id = '{CALLER}'");
        let mut beat = Box::pin(heartbeat.batch_execute(&beat_sql));
        drive_until(
            &client,
            &mut beat,
            &format!(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE pid = {pid} AND wait_event_type = 'Lock')"
            ),
        )
        .await?;
        blocker.batch_execute("COMMIT").await?;
        // The close is the row's sole locker, so its upgrade does not queue behind the waiter.
        let (outcome, beat) = tokio::join!(closing, beat);
        assert!(outcome.is_ok(), "{outcome:?}");
        beat?;
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn a_deferred_run_insert_commit_waits_on_the_session_row_lock() -> Result<()> {
    with_close_url(async |_client, _pool, url| {
        let holder = connect(&url).await?;
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM sessions WHERE id = '{CALLER}' FOR UPDATE"
            ))
            .await?;
        let writer = connect(&url).await?;
        writer
            .batch_execute(&format!(
                "SET lock_timeout = '300ms';
                 BEGIN;
                 SET CONSTRAINTS agent_runs_child_session_id_fkey DEFERRED;
                 {}",
                run(NEWER_RUN, CALLER, BLOCKER, "pending", "now()")
            ))
            .await?;
        let commit = writer.batch_execute("COMMIT").await;
        holder.batch_execute("ROLLBACK").await?;
        assert!(
            lock_timed_out(&commit),
            "the deferred check must wait on the session row lock: {commit:?}"
        );
        Ok(())
    })
}
