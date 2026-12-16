//! What an ended session held is released inside the caller's transaction, each release
//! idempotent: its worktrees, the clone it still holds, the run's spawn-lease marker, the
//! record of the sandbox diagnostics kept after it, and its step instance.

use gobby_agents::release::{
    SandboxRetention, clear_spawn_lease, record_sandbox_retention, release_clone,
    release_session_worktrees,
};
use gobby_agents::step_instances::delete_step_instances;
use gobby_core::postgres_pool::{LockTarget, Transaction};
use gobby_sessions::variables::StepInstanceMutation;

use super::*;

const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);
const OTHER_RUN: Uuid = Uuid::from_u128(402);
const CLONE: Uuid = Uuid::from_u128(701);
const VIOLATIONS: &str = "sandbox-retention/synthetic/violations.log";
const SETTINGS: &str = "sandbox-retention/synthetic/settings.json";
const RUN_STATE: &str = "SELECT jsonb_build_object(
       'metadata', resume_metadata_json,
       'moved', updated_at > to_timestamp(42))::text
     FROM agent_runs WHERE id = $1";

/// Seeds the ended run and another ended one, each bound to its own child session on the
/// machine.
fn seeded() -> Fixture {
    seeded_as("success")
}

fn seeded_as(status: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, status, None);
    fixture.seed_run(OTHER_RUN, "success", None);
    fixture
}

fn execute(fixture: &Fixture, statement: &str) {
    let mut client =
        connect_readwrite_without_grant(fixture.database.url()).expect("release seed connection");
    client.batch_execute(statement).expect(statement);
}

fn count(fixture: &Fixture, statement: &str) -> i64 {
    let mut client =
        connect_readwrite_without_grant(fixture.database.url()).expect("release count connection");
    client.query_one(statement, &[]).expect(statement).get(0)
}

/// Runs `release` in one transaction on its own pool and returns what it reported.
fn released<T: Send>(
    fixture: &Fixture,
    lock: Option<&dyn LockTarget>,
    release: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, TransactionError>,
) -> T {
    let pool = fixture.pool("gobby-gdaemon-release");
    runtime()
        .block_on(pool.transaction(lock, release))
        .expect("release transaction")
}

fn seed_metadata(fixture: &Fixture, run_id: Uuid, metadata: &str) {
    execute(
        fixture,
        &format!(
            "UPDATE agent_runs SET resume_metadata_json = {metadata},
               updated_at = to_timestamp(42) WHERE id = '{run_id}'"
        ),
    );
}

fn run_state(fixture: &Fixture, run_id: Uuid) -> Value {
    fixture.stored(RUN_STATE, run_id)
}

fn seed_clone(fixture: &Fixture, holder: Uuid) {
    execute(
        fixture,
        &format!(
            "INSERT INTO clones (id, project_id, machine_id, clone_path, agent_session_id, updated_at)
             VALUES ('{CLONE}', '10000000-0000-0000-0000-000000000001', '{MACHINE}',
                     'synthetic-clone', '{holder}', to_timestamp(42))"
        ),
    );
}

fn clone_state(fixture: &Fixture) -> Value {
    fixture.stored(
        "SELECT jsonb_build_object(
           'holder', agent_session_id, 'moved', updated_at > to_timestamp(42))::text
         FROM clones WHERE id = $1",
        CLONE,
    )
}

fn release_this_clone(fixture: &Fixture, expected: Uuid) -> bool {
    release_clone_as(fixture, MACHINE, expected)
}

fn release_clone_as(fixture: &Fixture, machine: Uuid, expected: Uuid) -> bool {
    released(fixture, None, async |tx| {
        release_clone(tx, machine, RUN, CLONE, expected).await
    })
}

fn release_worktrees_as(fixture: &Fixture, machine: Uuid) -> u64 {
    released(fixture, None, async |tx| {
        release_session_worktrees(tx, machine, RUN, session_for(RUN)).await
    })
}

fn seed_worktree(fixture: &Fixture, holder: Uuid) {
    execute(
        fixture,
        &format!(
            "INSERT INTO worktrees
               (id, project_id, machine_id, worktree_path, agent_session_id, updated_at)
             VALUES (gen_random_uuid(), '10000000-0000-0000-0000-000000000001', '{MACHINE}',
                     'synthetic-worktree-{holder}', '{holder}', to_timestamp(42))"
        ),
    );
}

fn held_worktrees(fixture: &Fixture, holder: Uuid) -> i64 {
    count(
        fixture,
        &format!(
            "SELECT count(*) FROM worktrees
             WHERE agent_session_id = '{holder}' AND updated_at = to_timestamp(42)"
        ),
    )
}

/// Seeds a worktree and the clone for the run's session, then checks that neither the
/// worktree nor the clone release frees anything.
fn assert_nothing_freed(fixture: &Fixture) {
    let holder = session_for(RUN);
    seed_worktree(fixture, holder);
    seed_clone(fixture, holder);

    assert_eq!(release_worktrees_as(fixture, MACHINE), 0);
    assert!(!release_this_clone(fixture, holder));
    assert_eq!(held_worktrees(fixture, holder), 1);
    assert_eq!(
        clone_state(fixture),
        json!({"holder": holder, "moved": false})
    );
}

fn clear(fixture: &Fixture, run_id: Uuid) -> bool {
    released(fixture, None, async |tx| {
        clear_spawn_lease(tx, run_id).await
    })
}

fn record(
    fixture: &Fixture,
    retained: &SandboxRetention,
    violations: Option<SandboxViolations>,
) -> bool {
    released(fixture, None, async |tx| {
        record_sandbox_retention(tx, RUN, retained, violations).await
    })
}

#[test]
fn release_session_worktrees_frees_every_worktree_the_session_holds() {
    let fixture = seeded();
    let holder = session_for(RUN);
    let other = session_for(OTHER_RUN);
    execute(
        &fixture,
        &format!(
            "INSERT INTO worktrees
               (id, project_id, machine_id, worktree_path, agent_session_id, updated_at)
             SELECT gen_random_uuid(), '10000000-0000-0000-0000-000000000001', '{MACHINE}',
                    'synthetic-worktree-' || n, '{holder}', to_timestamp(42)
             FROM generate_series(1, 51) AS n;
             INSERT INTO worktrees
               (id, project_id, machine_id, worktree_path, agent_session_id, updated_at)
             VALUES (gen_random_uuid(), '10000000-0000-0000-0000-000000000001', '{MACHINE}',
                     'synthetic-worktree-other', '{other}', to_timestamp(42));"
        ),
    );
    let release =
        async |tx: &Transaction<'_>| release_session_worktrees(tx, MACHINE, RUN, holder).await;

    assert_eq!(released(&fixture, None, release), 51);
    assert_eq!(
        count(
            &fixture,
            &format!("SELECT count(*) FROM worktrees WHERE agent_session_id = '{holder}'")
        ),
        0
    );
    assert_eq!(
        count(
            &fixture,
            "SELECT count(*) FROM worktrees
             WHERE agent_session_id IS NULL AND updated_at > to_timestamp(42)"
        ),
        51
    );
    assert_eq!(
        count(
            &fixture,
            &format!(
                "SELECT count(*) FROM worktrees
                 WHERE agent_session_id = '{other}' AND updated_at = to_timestamp(42)"
            )
        ),
        1
    );
    assert_eq!(released(&fixture, None, release), 0);
    fixture.teardown();
}

#[test]
fn release_clone_frees_the_clone_its_ended_session_holds() {
    let fixture = seeded();
    let holder = session_for(RUN);
    seed_clone(&fixture, holder);

    assert!(release_this_clone(&fixture, holder));
    assert_eq!(
        clone_state(&fixture),
        json!({"holder": null, "moved": true})
    );
    assert!(!release_this_clone(&fixture, holder));
    fixture.teardown();
}

#[test]
fn release_clone_leaves_a_clone_another_session_holds() {
    let fixture = seeded();
    let other = session_for(OTHER_RUN);
    seed_clone(&fixture, other);

    assert!(!release_this_clone(&fixture, session_for(RUN)));
    assert_eq!(
        clone_state(&fixture),
        json!({"holder": other, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn clear_spawn_lease_nulls_the_marker_and_keeps_the_key() {
    let fixture = seeded();
    seed_metadata(
        &fixture,
        RUN,
        &format!("'{{\"spawn_lease_run_id\": \"{RUN}\", \"kept\": 1}}'::jsonb"),
    );

    assert!(clear(&fixture, RUN));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"spawn_lease_run_id": null, "kept": 1}, "moved": true})
    );
    execute(
        &fixture,
        &format!("UPDATE agent_runs SET updated_at = to_timestamp(42) WHERE id = '{RUN}'"),
    );
    assert!(!clear(&fixture, RUN));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"spawn_lease_run_id": null, "kept": 1}, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn clear_spawn_lease_writes_a_null_marker_where_none_was_stored() {
    let fixture = seeded();
    seed_metadata(&fixture, RUN, "NULL");

    assert!(clear(&fixture, RUN));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"spawn_lease_run_id": null}, "moved": true})
    );
    assert!(!clear(&fixture, Uuid::from_u128(499)));
    fixture.teardown();
}

#[test]
fn record_sandbox_retention_merges_kept_paths_and_counts_into_the_sandbox_object() {
    let fixture = seeded();
    seed_metadata(
        &fixture,
        RUN,
        "'{\"sandbox\": {\"mode\": \"synthetic\"}, \"kept\": 1}'::jsonb",
    );
    let retained = SandboxRetention {
        violation_path: Some(VIOLATIONS.into()),
        settings_path: Some(SETTINGS.into()),
    };
    let counted = Some(SandboxViolations {
        count: 3,
        truncated: true,
    });
    let expected = json!({
        "sandbox": {
            "mode": "synthetic",
            "retained_violation_path": VIOLATIONS,
            "retained_settings_path": SETTINGS,
            "violation_count": 3,
            "violation_count_truncated": true,
        },
        "kept": 1,
    });

    assert!(record(&fixture, &retained, counted));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": expected, "moved": true})
    );
    execute(
        &fixture,
        &format!("UPDATE agent_runs SET updated_at = to_timestamp(42) WHERE id = '{RUN}'"),
    );
    assert!(!record(&fixture, &retained, counted));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": expected, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn record_sandbox_retention_writes_nothing_when_nothing_is_kept() {
    let fixture = seeded();
    seed_metadata(
        &fixture,
        RUN,
        "'{\"sandbox\": {\"mode\": \"synthetic\"}}'::jsonb",
    );
    let counted = Some(SandboxViolations {
        count: 3,
        truncated: false,
    });

    assert!(!record(&fixture, &SandboxRetention::default(), counted));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"sandbox": {"mode": "synthetic"}}, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn record_sandbox_retention_counts_violations_only_with_the_kept_log() {
    let fixture = seeded();
    seed_metadata(&fixture, RUN, "NULL");
    let retained = SandboxRetention {
        violation_path: None,
        settings_path: Some(SETTINGS.into()),
    };
    let counted = Some(SandboxViolations {
        count: 3,
        truncated: false,
    });

    assert!(record(&fixture, &retained, counted));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"sandbox": {"retained_settings_path": SETTINGS}}, "moved": true})
    );
    fixture.teardown();
}

#[test]
fn record_sandbox_retention_replaces_a_sandbox_value_that_is_not_an_object() {
    let fixture = seeded();
    seed_metadata(&fixture, RUN, "'{\"sandbox\": \"synthetic\"}'::jsonb");
    let retained = SandboxRetention {
        violation_path: Some(VIOLATIONS.into()),
        settings_path: None,
    };
    let counted = Some(SandboxViolations {
        count: 2,
        truncated: false,
    });

    assert!(record(&fixture, &retained, counted));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({
            "metadata": {"sandbox": {
                "retained_violation_path": VIOLATIONS,
                "violation_count": 2,
                "violation_count_truncated": false,
            }},
            "moved": true,
        })
    );
    fixture.teardown();
}

#[test]
fn delete_step_instances_removes_only_the_ended_sessions_instance() {
    let fixture = seeded();
    let holder = session_for(RUN);
    let other = session_for(OTHER_RUN);
    execute(
        &fixture,
        &format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{holder}', 'synthetic-release-agent', '{{}}'::jsonb),
                    (gen_random_uuid(), '{other}', 'synthetic-release-agent', '{{}}'::jsonb);"
        ),
    );
    let lock = StepInstanceMutation::new(holder);
    let delete = async |tx: &Transaction<'_>| delete_step_instances(tx, holder).await;

    assert_eq!(released(&fixture, Some(&lock), delete), 1);
    assert_eq!(
        count(
            &fixture,
            &format!("SELECT count(*) FROM agent_step_instances WHERE session_id = '{holder}'")
        ),
        0
    );
    assert_eq!(
        count(
            &fixture,
            &format!("SELECT count(*) FROM agent_step_instances WHERE session_id = '{other}'")
        ),
        1
    );
    assert_eq!(released(&fixture, Some(&lock), delete), 0);
    fixture.teardown();
}

#[test]
fn releases_free_a_session_that_ended_before_its_run_recorded_it() {
    let fixture = seeded();
    let holder = session_for(RUN);
    execute(
        &fixture,
        &format!("UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}'"),
    );
    seed_worktree(&fixture, holder);
    seed_clone(&fixture, holder);

    assert_eq!(release_worktrees_as(&fixture, MACHINE), 1);
    assert!(release_this_clone(&fixture, holder));
    assert_eq!(held_worktrees(&fixture, holder), 0);
    assert_eq!(
        clone_state(&fixture),
        json!({"holder": null, "moved": true})
    );
    fixture.teardown();
}

#[test]
fn releases_leave_a_live_run_untouched() {
    let fixture = seeded_as("running");
    seed_metadata(
        &fixture,
        RUN,
        &format!("'{{\"spawn_lease_run_id\": \"{RUN}\"}}'::jsonb"),
    );
    let retained = SandboxRetention {
        violation_path: None,
        settings_path: Some(SETTINGS.into()),
    };

    assert_nothing_freed(&fixture);
    assert!(!clear(&fixture, RUN));
    assert!(!record(&fixture, &retained, None));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"spawn_lease_run_id": RUN}, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn releases_free_nothing_for_another_machine() {
    let fixture = seeded();
    let holder = session_for(RUN);
    let elsewhere = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0002);
    seed_worktree(&fixture, holder);
    seed_clone(&fixture, holder);

    assert_eq!(release_worktrees_as(&fixture, elsewhere), 0);
    assert!(!release_clone_as(&fixture, elsewhere, holder));
    assert_eq!(held_worktrees(&fixture, holder), 1);
    assert_eq!(
        clone_state(&fixture),
        json!({"holder": holder, "moved": false})
    );
    fixture.teardown();
}

#[test]
fn releases_free_nothing_for_a_session_bound_to_another_run() {
    let fixture = seeded();
    fixture.change_binding(&format!(
        "UPDATE sessions SET agent_run_id = '{OTHER_RUN}' WHERE id = '{}'",
        session_for(RUN)
    ));

    assert_nothing_freed(&fixture);
    fixture.teardown();
}

#[test]
fn releases_free_nothing_when_the_run_recorded_another_child() {
    let fixture = seeded();
    execute(
        &fixture,
        &format!(
            "UPDATE agent_runs SET child_session_id = '{}' WHERE id = '{RUN}'",
            session_for(OTHER_RUN)
        ),
    );

    assert_nothing_freed(&fixture);
    fixture.teardown();
}

#[test]
fn clear_spawn_lease_keeps_a_marker_naming_another_run() {
    let fixture = seeded();
    seed_metadata(
        &fixture,
        RUN,
        &format!("'{{\"spawn_lease_run_id\": \"{OTHER_RUN}\"}}'::jsonb"),
    );

    assert!(!clear(&fixture, RUN));
    assert_eq!(
        run_state(&fixture, RUN),
        json!({"metadata": {"spawn_lease_run_id": OTHER_RUN}, "moved": false})
    );
    fixture.teardown();
}

/// How long the delete waits on the step instance lock before PostgreSQL refuses it.
const STEP_LOCK_WAIT: &str = "SET LOCAL lock_timeout = '200ms'";

#[test]
fn delete_step_instances_takes_the_step_lock_itself() {
    let fixture = seeded();
    let holder = session_for(RUN);
    execute(
        &fixture,
        &format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{holder}', 'synthetic-release-agent', '{{}}'::jsonb);"
        ),
    );
    let key = StepInstanceMutation::new(holder).keys().remove(0);
    let url = fixture.database.url().to_owned();
    let (held, holding) = std::sync::mpsc::channel();
    let (release, release_word) = std::sync::mpsc::channel::<()>();
    let rival = std::thread::spawn(move || {
        let mut client = connect_readwrite_without_grant(&url).expect("rival connection");
        let mut tx = client.transaction().expect("rival transaction");
        tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
            .expect("rival takes the step instance lock");
        held.send(()).expect("signal the held lock");
        release_word.recv().expect("wait for the release word");
        tx.commit().expect("rival releases the step instance lock");
    });
    holding.recv().expect("rival holds the lock");

    let pool = fixture.pool("gobby-gdaemon-release");
    let blocked = runtime().block_on(pool.transaction(None, async |tx| {
        tx.execute(STEP_LOCK_WAIT, &[]).await?;
        delete_step_instances(tx, holder).await
    }));
    let code = match &blocked {
        Err(TransactionError::Server(error)) => error.code().cloned(),
        _ => None,
    };
    release.send(()).expect("tell the rival to release");
    rival.join().expect("rival thread");

    assert_eq!(
        code,
        Some(tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE),
        "the delete waited on the rival's step instance lock: {blocked:?}"
    );
    let deleted = released(&fixture, None, async |tx| {
        delete_step_instances(tx, holder).await
    });
    assert_eq!(deleted, 1);
    fixture.teardown();
}
