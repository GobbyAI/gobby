use std::sync::Arc;
use std::time::Duration;

use gobby_agents::init_timeout::{
    InitExit, UninitializedRun, fail_uninitialized_run, uninitialized_runs,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

#[path = "init_timeout/process_intent.rs"]
mod process_intent;
#[path = "init_timeout/stop.rs"]
mod stop;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const INIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Seconds since a timed out run started: rounds to 151, truncates to 150.
const AGE: f64 = 150.7;
const DAYS_OLD: f64 = 3.0 * 24.0 * 3600.0;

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
    .expect("isolated migrated fixture");
    let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'init-timeout@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'init-timeout', '50000000-0000-0000-0000-000000000001'),
               ('{OTHER_MACHINE}', 'init-timeout-other', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'init-timeout');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'init-timeout-parent', '{MACHINE}', 'codex', '{PROJECT}', 1,
                'active');
             INSERT INTO deployment_runtime
               (deployment_token, fencing_epoch, grant_signing_secret) VALUES
               ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .expect("fixture rows");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            // Three: a stop holding the run row, a rival write queued behind it, and the
            // connection that sees the rival wait.
            max_size: 3,
            application_name: "gobby-gdaemon-init-timeout-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("fixture pool")
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test(&pool));
}

struct Seed {
    machine: Uuid,
    status: &'static str,
    pid: Option<i32>,
    started_seconds: Option<f64>,
    metadata: Option<&'static str>,
    counters: [i32; 2],
}

fn running(started_seconds: f64) -> Seed {
    Seed {
        machine: MACHINE,
        status: "running",
        pid: None,
        started_seconds: Some(started_seconds),
        metadata: None,
        counters: [0, 0],
    }
}

fn run_id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Seeds a run started `started_seconds` before the database's now.
async fn seed(pool: &Pool, run: Uuid, seed: Seed) {
    let client = pool.get().await.expect("seed connection");
    client
        .execute(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, pid,
                started_at, resume_metadata_json, tool_calls_count, turns_used)
             VALUES ($1, $2, $3, 'fixture', '', $4, $5,
                now() - $6::float8 * interval '1 second', $7::text::jsonb, $8, $9)",
            &[
                &run,
                &seed.machine,
                &PARENT,
                &seed.status,
                &seed.pid,
                &seed.started_seconds,
                &seed.metadata,
                &seed.counters[0],
                &seed.counters[1],
            ],
        )
        .await
        .expect("seed run");
}

/// Seeds the run's child session as a provider that never registered: its external id
/// is its own id, and it was created, updated and last active when the run started.
/// `change`, when not empty, is a SET list applied to it afterwards.
async fn seed_child(pool: &Pool, run: Uuid, started_seconds: f64, change: &str) {
    let child = Uuid::from_u128(run.as_u128() + 2_000);
    let seq_num = i32::try_from(run.as_u128() % 1_000).expect("small run id") + 10;
    let client = pool.get().await.expect("child connection");
    client
        .execute(
            &format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at, last_activity)
                 VALUES ($1, $5, '{MACHINE}', 'codex', '{PROJECT}', $2,
                    'active', $3, now() - $4::float8 * interval '1 second',
                    now() - $4::float8 * interval '1 second',
                    now() - $4::float8 * interval '1 second')"
            ),
            &[&child, &seq_num, &run, &started_seconds, &child.to_string()],
        )
        .await
        .expect("seed child");
    if !change.is_empty() {
        client
            .execute(
                &format!("UPDATE sessions SET {change} WHERE id = $1"),
                &[&child],
            )
            .await
            .expect("change child");
    }
    client
        .execute(
            "UPDATE agent_runs SET child_session_id = $1 WHERE id = $2",
            &[&child, &run],
        )
        .await
        .expect("bind child");
}

/// Seeds a timed out run whose child never initialized.
async fn seed_uninitialized(pool: &Pool, run: Uuid) {
    seed(pool, run, running(AGE)).await;
    seed_child(pool, run, AGE, "").await;
}

async fn seed_terminal(pool: &Pool, run: Uuid, state: &str) -> Uuid {
    let terminal = Uuid::from_u128(run.as_u128() + 1_000);
    let (identity, quarantine) = match state {
        "pending" => ("NULL, NULL, NULL", "NULL, NULL"),
        _ => (
            "'{\"synthetic\": true}', 'synthetic-' || $1::text, 'synthetic-epoch'",
            "to_timestamp(42), 'synthetic-action'",
        ),
    };
    let client = pool.get().await.expect("terminal connection");
    client
        .execute(
            &format!(
                "INSERT INTO terminals
                   (id, backend, ownership, state, spawn_key, machine_id, project_id,
                    agent_run_id, updated_at, locator, locator_key, host_epoch,
                    automatic_write_quarantined_at, automatic_write_quarantine_action_key)
                 VALUES ($1::text::uuid, 'native', 'gobby', $2, 'spawn-' || $1::text,
                    '{MACHINE}', '{PROJECT}', $3, to_timestamp(42), {identity}, {quarantine})"
            ),
            &[&terminal.to_string(), &state, &run],
        )
        .await
        .expect("seed terminal");
    client
        .execute(
            "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
            &[&terminal, &run],
        )
        .await
        .expect("bind terminal");
    terminal
}

async fn selected(pool: &Pool) -> Vec<UninitializedRun> {
    uninitialized_runs(pool, MACHINE, INIT_TIMEOUT)
        .await
        .expect("initialization timeout selection")
}

/// A selected run's id, exit and error.
type Selected = (Uuid, InitExit, String);

fn timed_out(run: Uuid, exit: InitExit) -> Selected {
    (
        run,
        exit,
        "Provider connection timed out: agent never initialized after 151s \
         (provider=fixture)"
            .into(),
    )
}

fn exits(runs: &[UninitializedRun]) -> Vec<Selected> {
    runs.iter()
        .map(|run| (run.id, run.exit.clone(), aged(run.error.clone())))
        .collect()
}

/// Seconds a loaded host may add to the age a timeout message names.
const AGE_SLACK: u32 = 30;

/// A timeout message with its age checked and written as 151s; other text unchanged.
/// Selection reads the age from the database clock, so load can add seconds to the
/// seeded 151 but never remove them.
fn aged(text: String) -> String {
    const LEAD: &str = "Provider connection timed out: agent never initialized after ";
    let Some(rest) = text.strip_prefix(LEAD) else {
        return text;
    };
    let (age, tail) = rest.split_once('s').expect("an age in seconds");
    let age: u32 = age.parse().expect("whole seconds");
    assert!((151..=151 + AGE_SLACK).contains(&age), "{text}");
    format!("{LEAD}151s{tail}")
}

fn ids(runs: &[UninitializedRun]) -> Vec<Uuid> {
    runs.iter().map(|run| run.id).collect()
}

#[test]
fn a_run_never_initialized_past_the_timeout_is_selected_with_its_age_rounded() {
    fixture(async |pool| {
        seed_uninitialized(pool, run_id(1)).await;

        assert_eq!(
            exits(&selected(pool).await),
            vec![timed_out(run_id(1), InitExit::Neither)]
        );
    });
}

#[test]
fn a_run_younger_than_the_timeout_or_without_a_start_stays() {
    fixture(async |pool| {
        seed_uninitialized(pool, run_id(1)).await;
        seed(pool, run_id(2), running(100.0)).await;
        seed_child(pool, run_id(2), 100.0, "").await;
        seed(
            pool,
            run_id(3),
            Seed {
                started_seconds: None,
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(3), AGE, "").await;

        assert_eq!(ids(&selected(pool).await), vec![run_id(1)]);
    });
}

#[test]
fn the_exit_names_a_pending_or_live_terminal_before_a_process() {
    fixture(async |pool| {
        for n in 1..=5 {
            let pid = matches!(n, 1 | 3 | 4).then_some(4_000 + n as i32);
            seed(
                pool,
                run_id(n),
                Seed {
                    pid,
                    ..running(AGE)
                },
            )
            .await;
            seed_child(pool, run_id(n), AGE, "").await;
        }
        let live = seed_terminal(pool, run_id(1), "live").await;
        let pending = seed_terminal(pool, run_id(2), "pending").await;
        let exited = seed_terminal(pool, run_id(3), "exited").await;
        seed_terminal(pool, run_id(5), "exited").await;

        assert_eq!(
            exits(&selected(pool).await),
            vec![
                timed_out(run_id(1), InitExit::Terminal(live)),
                timed_out(run_id(2), InitExit::Terminal(pending)),
                timed_out(
                    run_id(3),
                    InitExit::Process {
                        pid: 4_003,
                        terminal: Some(exited)
                    }
                ),
                timed_out(
                    run_id(4),
                    InitExit::Process {
                        pid: 4_004,
                        terminal: None
                    }
                ),
                timed_out(run_id(5), InitExit::Neither),
            ]
        );
    });
}

#[test]
fn each_sign_of_initialization_keeps_the_run() {
    fixture(async |pool| {
        seed_uninitialized(pool, run_id(1)).await;
        let signs = [
            "external_id = 'provider-session'",
            "context_injected = TRUE",
            "message_count = 1",
            "turn_count = 1",
            "tool_call_count = 1",
            "last_activity = created_at + interval '1 second'",
        ];
        for (n, sign) in (2..).zip(signs) {
            seed(pool, run_id(n), running(AGE)).await;
            seed_child(pool, run_id(n), AGE, sign).await;
        }
        seed(
            pool,
            run_id(8),
            Seed {
                counters: [1, 0],
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(8), AGE, "tool_call_count = NULL").await;
        seed(
            pool,
            run_id(9),
            Seed {
                counters: [0, 1],
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(9), AGE, "turn_count = NULL").await;

        assert_eq!(ids(&selected(pool).await), vec![run_id(1)]);
    });
}

#[test]
fn negative_session_counters_and_run_counters_behind_the_childs_count_nothing() {
    fixture(async |pool| {
        seed(pool, run_id(1), running(AGE)).await;
        seed_child(
            pool,
            run_id(1),
            AGE,
            "message_count = -1, turn_count = -1, tool_call_count = -1",
        )
        .await;
        seed(
            pool,
            run_id(2),
            Seed {
                counters: [3, 3],
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(2), AGE, "").await;

        assert_eq!(ids(&selected(pool).await), vec![run_id(1), run_id(2)]);
    });
}

#[test]
fn a_run_without_a_child_session_stays() {
    fixture(async |pool| {
        seed_uninitialized(pool, run_id(1)).await;
        seed(pool, run_id(2), running(AGE)).await;

        assert_eq!(ids(&selected(pool).await), vec![run_id(1)]);
    });
}

#[test]
fn queued_and_pending_runs_are_checked_while_settled_and_foreign_runs_stay() {
    fixture(async |pool| {
        let seeds = [
            (MACHINE, "running"),
            (MACHINE, "queued"),
            (MACHINE, "pending"),
            (OTHER_MACHINE, "running"),
            (MACHINE, "completed"),
            (MACHINE, "error"),
        ];
        for (n, (machine, status)) in (1..).zip(seeds) {
            seed(
                pool,
                run_id(n),
                Seed {
                    machine,
                    status,
                    ..running(AGE)
                },
            )
            .await;
            seed_child(pool, run_id(n), AGE, "").await;
        }

        assert_eq!(
            ids(&selected(pool).await),
            vec![run_id(1), run_id(2), run_id(3)]
        );
    });
}

#[test]
fn recovery_state_keeps_a_run_however_old() {
    fixture(async |pool| {
        let protected = [
            r#"{"reconciliation_pending": true}"#,
            r#"{"daemon_stop_resume_phase": "prepared"}"#,
            r#"{"daemon_stop_resume_phase": "launch_requested"}"#,
            r#"{"daemon_stop_resume_phase": "runtime_persisted"}"#,
        ];
        for (n, metadata) in (1..).zip(protected) {
            let seed_run = Seed {
                metadata: Some(metadata),
                ..running(DAYS_OLD)
            };
            seed(pool, run_id(n), seed_run).await;
            seed_child(pool, run_id(n), DAYS_OLD, "").await;
        }
        let unprotected = [
            r#"{"reconciliation_pending": "true"}"#,
            r#"{"daemon_stop_resume_phase": "finalized"}"#,
        ];
        for (n, metadata) in (5..).zip(unprotected) {
            seed(
                pool,
                run_id(n),
                Seed {
                    metadata: Some(metadata),
                    ..running(AGE)
                },
            )
            .await;
            seed_child(pool, run_id(n), AGE, "").await;
        }

        assert_eq!(ids(&selected(pool).await), vec![run_id(5), run_id(6)]);
    });
}

fn ignore_transitions() -> StatusSink {
    Arc::new(|_| {})
}

async fn selection_of(pool: &Pool, run: Uuid) -> UninitializedRun {
    selected(pool)
        .await
        .into_iter()
        .find(|selected| selected.id == run)
        .expect("the run is selected")
}

async fn fail(pool: &Pool, run: &UninitializedRun) -> bool {
    fail_uninitialized_run(pool, ignore_transitions(), MACHINE, INIT_TIMEOUT, run, &[])
        .await
        .expect("initialization timeout fail")
}

/// Status, error, pid, whether completed, and the stored counters.
type Stored = (String, Option<String>, Option<i32>, bool, [i32; 2]);

async fn stored(pool: &Pool, run: Uuid) -> Stored {
    let client = pool.get().await.expect("read connection");
    let row = client
        .query_one(
            "SELECT status, error, pid, completed_at IS NOT NULL, tool_calls_count, turns_used
             FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await
        .expect("stored run");
    (
        row.get(0),
        row.get::<_, Option<String>>(1).map(aged),
        row.get(2),
        row.get(3),
        [row.get(4), row.get(5)],
    )
}

async fn status(pool: &Pool, run: Uuid) -> String {
    stored(pool, run).await.0
}

async fn read_text(pool: &Pool, sql: &str, id: Uuid) -> String {
    let client = pool.get().await.expect("read connection");
    client
        .query_one(sql, &[&id])
        .await
        .expect("read row")
        .get(0)
}

async fn child_status(pool: &Pool, run: Uuid) -> String {
    let child = Uuid::from_u128(run.as_u128() + 2_000);
    read_text(pool, "SELECT status FROM sessions WHERE id = $1", child).await
}

async fn terminal_state(pool: &Pool, terminal: Uuid) -> String {
    read_text(pool, "SELECT state FROM terminals WHERE id = $1", terminal).await
}

/// Holds `run`'s row lock until the fail waits for it, then applies `change` and commits.
/// Returns the fail's answer and whether it waited.
async fn race_the_fail(pool: &Pool, run: &UninitializedRun, change: String) -> (bool, bool) {
    let blocker = pool.get().await.expect("blocker connection");
    blocker.batch_execute("BEGIN").await.expect("begin");
    blocker
        .execute(
            "SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await
        .expect("hold the run's lock");
    let settle = async {
        let mut waited = false;
        for _ in 0..500 {
            waited = blocker
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                       WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .expect("lock waiters")
                .get(0);
            if waited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        blocker
            .batch_execute(&format!("{change}; COMMIT"))
            .await
            .expect("change the run");
        waited
    };
    tokio::join!(fail(pool, run), settle)
}

const ERROR: &str =
    "Provider connection timed out: agent never initialized after 151s (provider=fixture)";

#[test]
fn a_pid_of_zero_is_no_process() {
    fixture(async |pool| {
        seed(
            pool,
            run_id(1),
            Seed {
                pid: Some(0),
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(1), AGE, "").await;

        assert_eq!(
            exits(&selected(pool).await),
            vec![timed_out(run_id(1), InitExit::Neither)]
        );
    });
}

#[test]
fn a_run_whose_process_left_an_exited_terminal_fails_and_its_child_session_expires() {
    fixture(async |pool| {
        seed(
            pool,
            run_id(1),
            Seed {
                pid: Some(4_001),
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(1), AGE, "").await;
        let terminal = seed_terminal(pool, run_id(1), "exited").await;
        let run = selection_of(pool, run_id(1)).await;

        assert!(fail(pool, &run).await, "the run was not failed");
        assert_eq!(
            stored(pool, run_id(1)).await,
            ("error".into(), Some(ERROR.into()), None, true, [0, 0])
        );
        assert_eq!(child_status(pool, run_id(1)).await, "expired");
        assert_eq!(terminal_state(pool, terminal).await, "exited");
    });
}

#[test]
fn a_run_with_neither_fails_with_the_counters_its_child_shows() {
    fixture(async |pool| {
        seed(
            pool,
            run_id(1),
            Seed {
                counters: [3, 3],
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(1), AGE, "").await;
        let run = selection_of(pool, run_id(1)).await;

        assert!(fail(pool, &run).await, "the run was not failed");
        assert_eq!(
            stored(pool, run_id(1)).await,
            ("error".into(), Some(ERROR.into()), None, true, [0, 0])
        );
        assert_eq!(child_status(pool, run_id(1)).await, "expired");
    });
}

#[test]
fn each_exit_fails_only_from_the_statuses_python_fails_it_from() {
    fixture(async |pool| {
        let seeds = [
            ("running", None),
            ("queued", None),
            ("pending", Some(4_003)),
            ("pending", None),
        ];
        for (n, (status, pid)) in (1..).zip(seeds) {
            seed(
                pool,
                run_id(n),
                Seed {
                    status,
                    pid,
                    ..running(AGE)
                },
            )
            .await;
            seed_child(pool, run_id(n), AGE, "").await;
        }
        seed_terminal(pool, run_id(3), "exited").await;
        let mut failed = Vec::new();
        for n in 1..=4 {
            failed.push(fail(pool, &selection_of(pool, run_id(n)).await).await);
        }

        assert_eq!(failed, vec![true, false, false, true]);
        assert_eq!(status(pool, run_id(2)).await, "queued");
        assert_eq!(status(pool, run_id(3)).await, "pending");
    });
}

#[test]
fn a_process_without_an_exited_terminal_a_live_terminal_or_run_counters_is_not_failed() {
    fixture(async |pool| {
        let seeds = [
            (None, [0, 0]),
            (Some(4_002), [0, 0]),
            (None, [0, 0]),
            (Some(4_004), [1, 0]),
        ];
        for (n, (pid, counters)) in (1..).zip(seeds) {
            seed(
                pool,
                run_id(n),
                Seed {
                    pid,
                    counters,
                    ..running(AGE)
                },
            )
            .await;
            seed_child(pool, run_id(n), AGE, "").await;
        }
        seed_terminal(pool, run_id(3), "live").await;
        seed_terminal(pool, run_id(4), "exited").await;
        let mut failed = Vec::new();
        for n in 1..=4 {
            failed.push(fail(pool, &selection_of(pool, run_id(n)).await).await);
        }

        assert_eq!(failed, vec![true, false, false, false]);
        for n in 2..=4 {
            assert_eq!(status(pool, run_id(n)).await, "running");
        }
    });
}

#[test]
fn a_selection_gone_stale_before_the_fail_is_refused() {
    fixture(async |pool| {
        seed_uninitialized(pool, run_id(1)).await;
        seed(
            pool,
            run_id(2),
            Seed {
                pid: Some(4_002),
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(2), AGE, "").await;
        seed_terminal(pool, run_id(2), "exited").await;
        let (control, stale) = (
            selection_of(pool, run_id(1)).await,
            selection_of(pool, run_id(2)).await,
        );
        let client = pool.get().await.expect("change connection");
        client
            .execute(
                "UPDATE agent_runs SET pid = 4999 WHERE id = $1",
                &[&run_id(2)],
            )
            .await
            .expect("new process");
        drop(client);

        assert_eq!(
            (fail(pool, &control).await, fail(pool, &stale).await),
            (true, false)
        );
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}

/// Seeds a control run with neither exit and a raced run whose process left an exited
/// terminal, and returns both selections.
async fn seed_race(pool: &Pool) -> (UninitializedRun, UninitializedRun) {
    seed_uninitialized(pool, run_id(1)).await;
    seed(
        pool,
        run_id(2),
        Seed {
            pid: Some(4_002),
            ..running(AGE)
        },
    )
    .await;
    seed_child(pool, run_id(2), AGE, "").await;
    seed_terminal(pool, run_id(2), "exited").await;
    (
        selection_of(pool, run_id(1)).await,
        selection_of(pool, run_id(2)).await,
    )
}

#[test]
fn a_child_initialized_while_the_fail_waits_keeps_the_run() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let child = Uuid::from_u128(run_id(2).as_u128() + 2_000);
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!("UPDATE sessions SET context_injected = TRUE WHERE id = '{child}'"),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}

#[test]
fn a_terminal_gone_live_while_the_fail_waits_keeps_the_run_and_its_terminal() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let terminal = Uuid::from_u128(run_id(2).as_u128() + 1_000);
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!("UPDATE terminals SET state = 'live' WHERE id = '{terminal}'"),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(status(pool, run_id(2)).await, "running");
        assert_eq!(terminal_state(pool, terminal).await, "live");
    });
}

#[test]
fn a_new_process_while_the_fail_waits_keeps_the_run() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!(
                "UPDATE agent_runs SET pid = 4999 WHERE id = '{}'",
                run_id(2)
            ),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(stored(pool, run_id(2)).await.2, Some(4_999));
    });
}

#[test]
fn a_run_settled_while_the_fail_waits_keeps_its_status() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!(
                "UPDATE agent_runs SET status = 'completed' WHERE id = '{}'",
                run_id(2)
            ),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(status(pool, run_id(2)).await, "completed");
    });
}

#[test]
fn a_run_restarted_while_the_fail_waits_keeps_the_run() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!(
                "UPDATE agent_runs SET started_at = started_at + interval '1 second'
                 WHERE id = '{}'",
                run_id(2)
            ),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}

#[test]
fn a_child_replaced_while_the_fail_waits_keeps_the_run() {
    fixture(async |pool| {
        let (control, raced) = seed_race(pool).await;
        let replacement = Uuid::from_u128(run_id(2).as_u128() + 3_000);
        let control_failed = fail(pool, &control).await;
        let (raced_failed, waited) = race_the_fail(
            pool,
            &raced,
            format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at, last_activity)
                 VALUES ('{replacement}', '{replacement}', '{MACHINE}', 'codex', '{PROJECT}',
                    600, 'active', '{run}', now() - interval '150 seconds',
                    now() - interval '150 seconds', now() - interval '150 seconds');
                 UPDATE agent_runs SET child_session_id = '{replacement}' WHERE id = '{run}'",
                run = run_id(2)
            ),
        )
        .await;

        assert_eq!((control_failed, raced_failed), (true, false));
        assert!(waited, "the fail never waited on the raced run's lock");
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}
