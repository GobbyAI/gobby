use super::*;
use std::pin::Pin;
use std::task::{Context, Waker};

use gobby_core::write_fence::WriteFence;
use gobby_daemon::pipeline_host::ExpansionCleanup;

#[path = "expansion_recovery.rs"]
mod recovery;

const ROOT: Uuid = Uuid::from_u128(0x7a51);
const TOKEN: &str = "expansion-cleanup-test";
const STALE: &str = "Expansion run exceeded stale timeout (30m)";

fn fixture() -> Fixture {
    let fixture = Fixture::new().expect("isolated DATABASE_URL required");
    fixture.sql(&format!(
        "INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{ROOT}', '{PROJECT}', 'Expansion root', 1);
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{TOKEN}', 1, 'fixture');"
    ));
    fixture
}

fn run(fixture: &Fixture, status: &str, age_minutes: i32, auto_apply: bool) -> Uuid {
    let id = Uuid::new_v4();
    fixture.query(
        "INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source,
                                    options_json, updated_at, error)
         VALUES ($1, $2, $3, $4, 'task', $5, now() - make_interval(mins => $6),
                 CASE WHEN $4 = 'failed' THEN 'Synthetic failure' END)
         RETURNING id",
        &[
            &id,
            &ROOT,
            &PROJECT,
            &status,
            &json!({"auto_apply": auto_apply}),
            &age_minutes,
        ],
    );
    id
}

fn row(fixture: &Fixture, id: Uuid) -> (String, Option<String>, bool) {
    let rows = fixture.query(
        "SELECT status, error, completed_at IS NOT NULL FROM expansion_runs WHERE id = $1",
        &[&id],
    );
    (rows[0].get(0), rows[0].get(1), rows[0].get(2))
}

fn pool(fixture: &Fixture) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            fixture._database.url(),
            PoolSettings {
                application_name: "gobby-gdaemon-expansion-cleanup-test".into(),
                max_size: 2,
                acquire_timeout: secs(5),
            },
        )
        .expect("build cleanup pool")
        .with_fence(WriteFence::new(TOKEN, 1)),
    )
}

fn assert_pending(wait: Pin<&mut impl Future>) {
    assert!(
        wait.poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

#[test]
fn expansion_slot_leaves_unfinished_runs_pending_and_reads_terminal_outcomes() {
    let fixture = fixture();
    let reads = CompletionReads::native(Arc::clone(&fixture.pool));
    for (status, auto_apply) in [
        ("pending", true),
        ("running", true),
        ("compiled", true),
        ("applying", true),
    ] {
        let id = run(&fixture, status, 60, auto_apply);
        assert_eq!(fixture.run(reads.read(id)), Ok(DurableCompletion::Pending));
    }
    let legacy = run(&fixture, "compiled", 60, true);
    fixture.query(
        "UPDATE expansion_runs SET options_json = '{}' WHERE id = $1",
        &[&legacy],
    );
    assert_eq!(
        fixture.run(reads.read(legacy)),
        Ok(DurableCompletion::Pending)
    );
    for status in ["completed", "failed", "cancelled"] {
        let id = run(&fixture, status, 60, true);
        let Ok(DurableCompletion::Settled(outcome)) = fixture.run(reads.read(id)) else {
            panic!("{status} run must settle its wait");
        };
        assert_eq!(outcome["status"], status);
        assert_eq!(outcome["run"]["id"], id.to_string());
        if status == "failed" {
            assert_eq!(outcome["error"], "Synthetic failure");
        }
    }
    assert_eq!(
        fixture.run(reads.read(DONE)),
        Ok(DurableCompletion::Missing)
    );
}

#[test]
fn compile_only_expansion_settles_a_durable_wait_at_compiled() {
    let fixture = fixture();
    let id = run(&fixture, "compiled", 60, false);
    let reads = CompletionReads::native(Arc::clone(&fixture.pool));

    let read = fixture.run(reads.read(id));
    let Ok(DurableCompletion::Settled(outcome)) = read else {
        panic!("a committed compile-only run must settle its waiter: {read:?}");
    };
    assert_eq!(outcome["status"], "compiled");
    assert_eq!(outcome["run"]["id"], id.to_string());
    assert_eq!(outcome["run"]["status"], "compiled");
    assert_eq!(outcome["run"]["options"]["auto_apply"], false);
    assert_eq!(row(&fixture, id).0, "compiled");
}

#[test]
fn one_native_wait_host_resolves_all_durable_kinds_and_releases_entries() {
    let Some(fx) = Fixture::new() else { return };
    fx.sql(&format!(
        "INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{ROOT}', '{PROJECT}', 'Expansion root', 1)"
    ));
    let agent = Uuid::new_v4();
    fx.query(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
         VALUES ($1, $2, $3, 'codex', 'fixture', 'success') RETURNING id",
        &[&agent, &MACHINE, &FIRST],
    );
    let pipeline = fx.execution("completed", Some(json!({"finished": true})), None);
    let expansion = run(&fx, "completed", 0, true);
    let failed_expansion = run(&fx, "failed", 0, true);
    let cancelled_expansion = run(&fx, "cancelled", 0, true);
    let waiter = Arc::default();
    let host = host(&waiter, CompletionReads::native(Arc::clone(&fx.pool)));

    for (id, status) in [
        (agent, "success"),
        (pipeline, "completed"),
        (expansion, "completed"),
        (failed_expansion, "failed"),
        (cancelled_expansion, "cancelled"),
    ] {
        let result = fx
            .run(host.wait(request(id, None)))
            .expect("durable result");
        assert_eq!(result["status"], status);
        if id == failed_expansion {
            assert_eq!(result["error"], "Synthetic failure");
        }
        assert_eq!(waiter.notify(id, &delivered()), 0, "settled {id}");
    }
    assert_eq!(
        fx.run(host.wait(request(DONE, None))),
        Err(WaitFailure::NotRegistered)
    );
    assert_eq!(waiter.notify(DONE, &delivered()), 0);

    fx.sql("ALTER TABLE agent_runs RENAME TO unavailable_agent_runs");
    let unreadable = Uuid::new_v4();
    assert_eq!(
        fx.run(host.wait(request(unreadable, Some(Duration::ZERO)))),
        Err(WaitFailure::TimedOut)
    );
    let pending = fx.execution("running", None, None);
    fx.run(async {
        let mut wait = Box::pin(host.wait(request(pending, None)));
        assert_pending(wait.as_mut());
        drop(wait);
    });
    assert_eq!(waiter.notify(pending, &delivered()), 0, "cancelled wait");
}

#[test]
fn expansion_cleanup_publishes_once_and_leaves_other_runs_alone() {
    let fixture = fixture();
    let stale = run(&fixture, "running", 60, true);
    let applying = run(&fixture, "applying", 60, true);
    let watching = [
        (run(&fixture, "running", 29, true), "running"),
        (run(&fixture, "pending", 60, true), "pending"),
        (run(&fixture, "compiled", 60, false), "compiled"),
        (run(&fixture, "completed", 60, true), "completed"),
    ];
    let waiter = Arc::new(CompletionWaiter::default());
    let cleanup = ExpansionCleanup::new(pool(&fixture), Arc::clone(&waiter));
    fixture.run(async {
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut wait = std::pin::pin!(waiter.wait(stale, None, &pending));
        assert_pending(wait.as_mut());
        assert_eq!(cleanup.run().await.expect("sweep"), 2);
        let notice = wait.await.expect("sweep releases the waiter");
        assert_eq!(notice["run"]["id"], stale.to_string());
        assert_eq!(notice["error"], STALE);
        assert_eq!(cleanup.run().await.expect("second sweep"), 0);
    });
    for id in [stale, applying] {
        assert_eq!(
            row(&fixture, id),
            ("failed".into(), Some(STALE.into()), true)
        );
    }
    for (id, status) in watching {
        assert_eq!(row(&fixture, id), (status.into(), None, false));
    }
}

#[test]
fn expansion_startup_retains_a_prepare_with_no_registered_checkout() {
    let fixture = fixture();
    let prepared = run(&fixture, "running", 60, false);
    let unprepared = run(&fixture, "running", 60, false);
    let path = ".gobby/plans/task-1-synthetic.md";
    let checkpoint = json!({
        "compile_prepare": {
            "registry_id": Uuid::new_v4(),
            "plan_path": path,
            "original_hash": "a".repeat(64),
            "candidate": "# Synthetic plan\n",
            "compiled_spec": {},
            "compile_validation": {},
            "expansion_qa": {},
            "checkout": {"kind": "primary", "root_digest": "b".repeat(64)}
        }
    });
    fixture.query(
        "UPDATE expansion_runs
         SET input_source = 'plan', plan_file = $2, checkpoints_json = $3
         WHERE id = $1",
        &[&prepared, &path, &checkpoint],
    );
    let pool = pool(&fixture);
    let reads = CompletionReads::native(Arc::clone(&pool));
    let cleanup = ExpansionCleanup::new(pool, Arc::new(CompletionWaiter::default()));

    fixture
        .run(cleanup.run())
        .expect("startup cleanup succeeds");

    assert_eq!(row(&fixture, unprepared).0, "failed");
    assert_eq!(row(&fixture, prepared).0, "running");
    assert_eq!(
        fixture.run(reads.read(prepared)),
        Ok(DurableCompletion::Pending)
    );
    let rows = fixture.query(
        "SELECT checkpoints_json FROM expansion_runs WHERE id = $1",
        &[&prepared],
    );
    assert_eq!(rows[0].get::<_, Value>(0), checkpoint);
}

#[test]
fn expansion_cleanup_refuses_superseded_revoked_and_failed_commits() {
    let fixture = fixture();
    let stale = run(&fixture, "running", 60, true);
    let waiter = Arc::new(CompletionWaiter::default());
    let armed = pool(&fixture);
    let cleanup = ExpansionCleanup::new(Arc::clone(&armed), Arc::clone(&waiter));
    fixture.sql("UPDATE deployment_runtime SET fencing_epoch = 2");
    assert!(fixture.run(cleanup.run()).is_err(), "superseded lease");
    assert_eq!(row(&fixture, stale), ("running".into(), None, false));
    fixture.sql("UPDATE deployment_runtime SET fencing_epoch = 1");
    armed.revoke_fence();
    assert!(fixture.run(cleanup.run()).is_err(), "revoked lease");
    assert_eq!(row(&fixture, stale), ("running".into(), None, false));

    fixture.sql(
        "CREATE FUNCTION reject_expansion_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'synthetic commit refusal'; END $$;
         CREATE CONSTRAINT TRIGGER reject_expansion_commit AFTER UPDATE ON expansion_runs
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_expansion_commit();",
    );
    let cleanup = ExpansionCleanup::new(pool(&fixture), Arc::clone(&waiter));
    fixture.run(async {
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut wait = std::pin::pin!(waiter.wait(stale, None, &pending));
        assert_pending(wait.as_mut());
        assert!(
            cleanup.run().await.is_err(),
            "deferred trigger refuses commit"
        );
        assert_pending(wait.as_mut());
    });
    assert_eq!(row(&fixture, stale), ("running".into(), None, false));
}

#[test]
fn expansion_cleanup_rechecks_when_a_run_changes_while_the_update_waits() {
    let fixture = fixture();
    let freshened = run(&fixture, "running", 60, true);
    let completed = run(&fixture, "applying", 60, true);
    let cleanup = ExpansionCleanup::new(pool(&fixture), Arc::default());
    fixture.run(async {
        let (mut client, connection) =
            tokio_postgres::connect(fixture._database.url(), tokio_postgres::NoTls)
                .await
                .expect("race connection");
        let connection = tokio::spawn(connection);
        let tx = client.transaction().await.expect("race transaction");
        tx.execute(
            "UPDATE expansion_runs SET updated_at = now() WHERE id = $1",
            &[&freshened],
        )
        .await
        .expect("refresh run");
        tx.execute(
            "UPDATE expansion_runs SET status = 'completed' WHERE id = $1",
            &[&completed],
        )
        .await
        .expect("complete run");
        let mut sweep = tokio::spawn(async move { cleanup.run().await });
        let wait_for_lock = async {
            loop {
                tx.execute("SELECT pg_stat_clear_snapshot()", &[])
                    .await
                    .expect("fresh activity");
                let waiting: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE application_name = 'gobby-gdaemon-expansion-cleanup-test'
                   AND wait_event_type = 'Lock')",
                        &[],
                    )
                    .await
                    .expect("sweep activity")
                    .get(0);
                if waiting {
                    break;
                }
            }
        };
        tokio::select! {
            joined = &mut sweep => panic!("sweep never waited on the row lock: {joined:?}"),
            result = tokio::time::timeout(secs(10), wait_for_lock) => {
                result.expect("sweep did not reach the row lock");
            }
        }
        tx.commit().await.expect("commit race changes");
        assert_eq!(sweep.await.expect("sweep task").expect("sweep"), 0);
        drop(client);
        connection
            .await
            .expect("connection task")
            .expect("connection");
    });
    assert_eq!(row(&fixture, freshened), ("running".into(), None, false));
    assert_eq!(row(&fixture, completed), ("completed".into(), None, false));
}
