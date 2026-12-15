use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_agents::stuck::{TaskLoop, task_loop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const SESSION: Uuid = Uuid::from_u128(301);
const OTHER_SESSION: Uuid = Uuid::from_u128(302);
const TASK_A: Uuid = Uuid::from_u128(501);
const TASK_B: Uuid = Uuid::from_u128(502);
const TASK_C: Uuid = Uuid::from_u128(503);

fn fixture(test: impl AsyncFnOnce(&Pool)) {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("migrated task-loop fixture database");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-task-loop-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("task-loop fixture pool");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("task-loop fixture runtime")
        .block_on(async {
            let client = pool.get().await.expect("seed connection");
            client
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash) VALUES
                       ('50000000-0000-0000-0000-000000000001', 'task-loop@example.test', 'Synthetic', 'synthetic');
                     INSERT INTO machines (id, hostname, owner_user_id) VALUES
                       ('{MACHINE}', 'fixture-task-loop', '50000000-0000-0000-0000-000000000001');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-task-loop');
                     INSERT INTO sessions
                       (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                       ('{SESSION}', 'loop-session', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active'),
                       ('{OTHER_SESSION}', 'loop-other', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active');"
                ))
                .await
                .expect("seed task-loop sessions");
            drop(client);
            test(&pool).await;
        });
    drop(pool);
    database
        .teardown()
        .expect("drop task-loop fixture database");
}

/// The instant every case reads at.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

/// Stores one selection of `task` by `session`, `minutes` before `now`.
async fn select(pool: &Pool, session: Uuid, task: Uuid, minutes: u64) {
    let selected_at = now() - Duration::from_secs(minutes * 60);
    let client = pool.get().await.expect("selection seed connection");
    client
        .execute(
            "INSERT INTO task_selection_history (session_id, task_id, selected_at)
             VALUES ($1, $2, $3)",
            &[&session, &task, &selected_at],
        )
        .await
        .expect("seed synthetic task selection");
}

async fn read(pool: &Pool, window: u32) -> Option<TaskLoop> {
    pool.read_snapshot(async |tx| task_loop(tx, SESSION, now(), window, 3).await)
        .await
        .expect("task-loop read")
}

fn found(task_id: Uuid, selection_count: u32) -> Option<TaskLoop> {
    Some(TaskLoop {
        task_id,
        selection_count,
        threshold: 3,
    })
}

#[test]
fn three_selections_of_one_task_within_the_hour_are_a_loop() {
    fixture(async |pool| {
        for minutes in [50, 30, 10] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        assert_eq!(read(pool, 10).await, found(TASK_A, 3));
    });
}

#[test]
fn selections_an_hour_or_more_old_do_not_count() {
    fixture(async |pool| {
        for minutes in [61, 60, 30, 20, 10] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        assert_eq!(read(pool, 10).await, found(TASK_A, 3));
    });
}

#[test]
fn only_the_newest_window_selections_count() {
    fixture(async |pool| {
        for minutes in [50, 45, 40] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        for minutes in [30, 20, 10] {
            select(pool, SESSION, TASK_B, minutes).await;
        }
        select(pool, SESSION, TASK_C, 5).await;
        assert_eq!(read(pool, 4).await, found(TASK_B, 3));
    });
}

#[test]
fn the_most_selected_task_is_the_loop() {
    fixture(async |pool| {
        for minutes in [50, 40, 30] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        for minutes in [25, 20, 15, 10] {
            select(pool, SESSION, TASK_B, minutes).await;
        }
        assert_eq!(read(pool, 10).await, found(TASK_B, 4));
    });
}

#[test]
fn the_lowest_task_id_breaks_a_tie() {
    fixture(async |pool| {
        for minutes in [50, 40, 30] {
            select(pool, SESSION, TASK_B, minutes).await;
        }
        for minutes in [25, 20, 15] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        assert_eq!(read(pool, 10).await, found(TASK_A, 3));
    });
}

#[test]
fn another_sessions_selections_do_not_count() {
    fixture(async |pool| {
        for minutes in [30, 20, 10] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        for minutes in [25, 15] {
            select(pool, OTHER_SESSION, TASK_A, minutes).await;
        }
        assert_eq!(read(pool, 10).await, found(TASK_A, 3));
    });
}

#[test]
fn fewer_selections_than_the_threshold_are_no_loop() {
    fixture(async |pool| {
        for minutes in [40, 20] {
            select(pool, SESSION, TASK_A, minutes).await;
        }
        for minutes in [30, 10] {
            select(pool, SESSION, TASK_B, minutes).await;
        }
        assert_eq!(read(pool, 10).await, None);
    });
}
