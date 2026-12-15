use std::sync::Arc;
use std::time::Duration;

use gobby_agents::stale::time_out_stale_runs;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const DEFAULT_TIMEOUT_MINUTES: i32 = 30;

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
               ('50000000-0000-0000-0000-000000000001', 'stale-running@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'stale-running', '50000000-0000-0000-0000-000000000001'),
               ('{OTHER_MACHINE}', 'stale-running-other', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'stale-running');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'stale-running-parent', '{MACHINE}', 'codex', '{PROJECT}', 1,
                'active');
             INSERT INTO deployment_runtime
               (deployment_token, fencing_epoch, grant_signing_secret) VALUES
               ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .expect("fixture rows");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-stale-running-test".into(),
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
    idle_minutes: i32,
    timeout_seconds: Option<f32>,
    metadata: Option<&'static str>,
    counters: [i32; 2],
}

fn running(idle_minutes: i32) -> Seed {
    Seed {
        machine: MACHINE,
        status: "running",
        pid: None,
        idle_minutes,
        timeout_seconds: None,
        metadata: None,
        counters: [0, 0],
    }
}

/// Seeds a run whose start, creation and last update are `idle_minutes` before the
/// database's `now()`.
async fn seed(pool: &Pool, run: Uuid, seed: Seed) {
    let client = pool.get().await.expect("seed connection");
    client
        .execute(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, pid,
                timeout_seconds, started_at, created_at, updated_at, resume_metadata_json,
                tool_calls_count, turns_used)
             VALUES ($1, $2, $3, 'fixture', '', $4, $5, $6,
                now() - $7::int * interval '1 minute', now() - $7::int * interval '1 minute',
                now() - $7::int * interval '1 minute', $8::text::jsonb, $9, $10)",
            &[
                &run,
                &seed.machine,
                &PARENT,
                &seed.status,
                &seed.pid,
                &seed.timeout_seconds,
                &seed.idle_minutes,
                &seed.metadata,
                &seed.counters[0],
                &seed.counters[1],
            ],
        )
        .await
        .expect("seed run");
}

/// Seeds the run's child session, bound to the run, last updated `idle_minutes` ago.
async fn seed_child(pool: &Pool, run: Uuid, idle_minutes: i32, counters: [i32; 2]) -> Uuid {
    let child = Uuid::from_u128(run.as_u128() + 2_000);
    let seq_num = i32::try_from(run.as_u128() % 1_000).expect("small run id") + 10;
    let client = pool.get().await.expect("child connection");
    client
        .execute(
            &format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, updated_at, tool_call_count, turn_count)
                 VALUES ($1, $7, '{MACHINE}', 'codex', '{PROJECT}', $2,
                    'active', $3, now() - $4::int * interval '1 minute', $5, $6)"
            ),
            &[
                &child,
                &seq_num,
                &run,
                &idle_minutes,
                &counters[0],
                &counters[1],
                &format!("child-{child}"),
            ],
        )
        .await
        .expect("seed child");
    client
        .execute(
            "UPDATE agent_runs SET child_session_id = $1 WHERE id = $2",
            &[&child, &run],
        )
        .await
        .expect("bind child");
    child
}

async fn set_parent_counters(pool: &Pool, counters: Option<[i32; 2]>) {
    let client = pool.get().await.expect("parent connection");
    client
        .execute(
            "UPDATE sessions SET tool_call_count = $1, turn_count = $2 WHERE id = $3",
            &[&counters.map(|c| c[0]), &counters.map(|c| c[1]), &PARENT],
        )
        .await
        .expect("parent counters");
}

async fn seed_terminal(pool: &Pool, run: Uuid, state: &str) {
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
}

fn ignore_transitions() -> StatusSink {
    Arc::new(|_| {})
}

async fn sweep(pool: &Pool) -> Vec<Uuid> {
    let swept = time_out_stale_runs(
        pool,
        ignore_transitions(),
        MACHINE,
        DEFAULT_TIMEOUT_MINUTES,
        &[],
    )
    .await
    .expect("stale running sweep");
    assert!(swept.failed.is_empty(), "failed: {:?}", swept.failed);
    swept.timed_out
}

/// Holds the `locked` runs' row locks, then runs a sweep. Once the sweep waits on a held
/// lock, or after five seconds, applies `change` and commits. Returns the sweep's timed
/// out runs and whether it waited.
async fn race_the_sweep(pool: &Pool, locked: &[Uuid], change: String) -> (Vec<Uuid>, bool) {
    let blocker = pool.get().await.expect("blocker connection");
    blocker.batch_execute("BEGIN").await.expect("begin");
    blocker
        .execute(
            "SELECT 1 FROM agent_runs WHERE id = ANY ($1) FOR UPDATE",
            &[&locked],
        )
        .await
        .expect("hold the runs' locks");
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
            .expect("change the runs");
        waited
    };
    tokio::join!(sweep(pool), settle)
}

#[derive(Debug, PartialEq)]
struct Stored {
    status: String,
    error: Option<String>,
    pid: Option<i32>,
    completed: bool,
    counters: [Option<i32>; 2],
}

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
    Stored {
        status: row.get(0),
        error: row.get(1),
        pid: row.get(2),
        completed: row.get(3),
        counters: [row.get(4), row.get(5)],
    }
}

fn timed_out(error: &str, counters: [i32; 2]) -> Stored {
    Stored {
        status: "timeout".into(),
        error: Some(error.into()),
        pid: None,
        completed: true,
        counters: [Some(counters[0]), Some(counters[1])],
    }
}

async fn status(pool: &Pool, run: Uuid) -> String {
    stored(pool, run).await.status
}

#[test]
fn an_idle_run_times_out_after_the_default_timeout() {
    fixture(async |pool| {
        let (old, young) = (Uuid::from_u128(401), Uuid::from_u128(402));
        seed(pool, old, running(31)).await;
        seed(pool, young, running(29)).await;

        assert_eq!(sweep(pool).await, vec![old]);
        assert_eq!(
            stored(pool, old).await,
            timed_out("Exceeded default timeout (30m)", [0, 0])
        );
        assert_eq!(status(pool, young).await, "running");
    });
}

#[test]
fn a_run_with_its_own_timeout_uses_it_and_truncates_the_seconds() {
    fixture(async |pool| {
        let (short, long, unexpired) = (
            Uuid::from_u128(411),
            Uuid::from_u128(412),
            Uuid::from_u128(413),
        );
        seed(
            pool,
            short,
            Seed {
                timeout_seconds: Some(90.7),
                ..running(2)
            },
        )
        .await;
        seed(
            pool,
            long,
            Seed {
                timeout_seconds: Some(3_600.0),
                ..running(31)
            },
        )
        .await;
        seed(
            pool,
            unexpired,
            Seed {
                timeout_seconds: Some(600.0),
                ..running(2)
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![short]);
        assert_eq!(
            stored(pool, short).await,
            timed_out("Exceeded timeout (90s)", [0, 0])
        );
        assert_eq!(status(pool, long).await, "running");
        assert_eq!(status(pool, unexpired).await, "running");
    });
}

#[test]
fn a_process_or_a_pending_or_live_terminal_keeps_the_run() {
    fixture(async |pool| {
        let (with_pid, pending, live, exited) = (
            Uuid::from_u128(421),
            Uuid::from_u128(422),
            Uuid::from_u128(423),
            Uuid::from_u128(424),
        );
        seed(
            pool,
            with_pid,
            Seed {
                pid: Some(4242),
                ..running(31)
            },
        )
        .await;
        for run in [pending, live, exited] {
            seed(pool, run, running(31)).await;
        }
        seed_terminal(pool, pending, "pending").await;
        seed_terminal(pool, live, "live").await;
        seed_terminal(pool, exited, "exited").await;

        assert_eq!(sweep(pool).await, vec![exited]);
        for run in [with_pid, pending, live] {
            assert_eq!(status(pool, run).await, "running");
        }
    });
}

#[test]
fn the_child_sessions_last_update_is_the_runs_last_activity() {
    fixture(async |pool| {
        let (fresh_child, stale_child) = (Uuid::from_u128(431), Uuid::from_u128(432));
        seed(pool, fresh_child, running(31)).await;
        seed_child(pool, fresh_child, 5, [0, 0]).await;
        seed(pool, stale_child, running(5)).await;
        seed_child(pool, stale_child, 31, [0, 0]).await;

        assert_eq!(sweep(pool).await, vec![stale_child]);
        assert_eq!(status(pool, fresh_child).await, "running");
    });
}

#[test]
fn counters_come_from_the_child_then_the_parent_and_the_child_session_expires() {
    fixture(async |pool| {
        let (with_child, without_child) = (Uuid::from_u128(441), Uuid::from_u128(442));
        set_parent_counters(pool, Some([5, 2])).await;
        seed(
            pool,
            with_child,
            Seed {
                counters: [9, 9],
                ..running(31)
            },
        )
        .await;
        let child = seed_child(pool, with_child, 31, [7, 3]).await;
        seed(
            pool,
            without_child,
            Seed {
                counters: [9, 9],
                ..running(31)
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![with_child, without_child]);
        assert_eq!(
            stored(pool, with_child).await,
            timed_out("Exceeded default timeout (30m)", [7, 3])
        );
        assert_eq!(
            stored(pool, without_child).await,
            timed_out("Exceeded default timeout (30m)", [5, 2])
        );
        let client = pool.get().await.expect("session connection");
        let session_status: String = client
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&child])
            .await
            .expect("child session")
            .get(0);
        assert_eq!(session_status, "expired");
    });
}

#[test]
fn counters_fall_back_to_the_runs_own_when_no_session_has_them() {
    fixture(async |pool| {
        let run = Uuid::from_u128(451);
        set_parent_counters(pool, None).await;
        seed(
            pool,
            run,
            Seed {
                counters: [4, 1],
                ..running(31)
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![run]);
        assert_eq!(
            stored(pool, run).await,
            timed_out("Exceeded default timeout (30m)", [4, 1])
        );
    });
}

#[test]
fn another_machines_run_and_a_pending_run_stay() {
    fixture(async |pool| {
        let (other, pending, control) = (
            Uuid::from_u128(461),
            Uuid::from_u128(462),
            Uuid::from_u128(463),
        );
        seed(
            pool,
            other,
            Seed {
                machine: OTHER_MACHINE,
                ..running(31)
            },
        )
        .await;
        seed(
            pool,
            pending,
            Seed {
                status: "pending",
                ..running(31)
            },
        )
        .await;
        seed(pool, control, running(31)).await;

        assert_eq!(sweep(pool).await, vec![control]);
        assert_eq!(status(pool, other).await, "running");
        assert_eq!(status(pool, pending).await, "pending");
    });
}

#[test]
fn a_resume_in_flight_is_exempt_until_its_last_update_is_an_hour_old() {
    fixture(async |pool| {
        let (reconciling, launching, old_reconciling) = (
            Uuid::from_u128(471),
            Uuid::from_u128(472),
            Uuid::from_u128(473),
        );
        let reconciliation = Some(r#"{"reconciliation_pending": true}"#);
        seed(
            pool,
            reconciling,
            Seed {
                metadata: reconciliation,
                ..running(31)
            },
        )
        .await;
        seed(
            pool,
            launching,
            Seed {
                metadata: Some(r#"{"daemon_stop_resume_phase": "launch_requested"}"#),
                ..running(31)
            },
        )
        .await;
        seed(
            pool,
            old_reconciling,
            Seed {
                metadata: reconciliation,
                ..running(61)
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![old_reconciling]);
        assert_eq!(status(pool, reconciling).await, "running");
        assert_eq!(status(pool, launching).await, "running");
    });
}

#[test]
fn a_run_settled_while_the_sweep_waits_for_its_lock_keeps_its_status() {
    fixture(async |pool| {
        let (control, settling) = (Uuid::from_u128(481), Uuid::from_u128(482));
        seed(pool, control, running(31)).await;
        seed(pool, settling, running(31)).await;
        let (swept, waited) = race_the_sweep(
            pool,
            &[settling],
            format!("UPDATE agent_runs SET status = 'success' WHERE id = '{settling}'"),
        )
        .await;

        assert_eq!(swept, vec![control]);
        assert!(waited, "the sweep never waited on the settling run's lock");
        assert_eq!(status(pool, settling).await, "success");
    });
}

#[test]
fn a_run_resumed_or_active_while_the_sweep_waits_for_its_lock_keeps_running() {
    fixture(async |pool| {
        let (control, resumed, active) = (
            Uuid::from_u128(491),
            Uuid::from_u128(492),
            Uuid::from_u128(493),
        );
        for run in [control, resumed, active] {
            seed(pool, run, running(31)).await;
        }
        let (swept, waited) = race_the_sweep(
            pool,
            &[resumed, active],
            format!(
                "UPDATE agent_runs SET pid = 4242 WHERE id = '{resumed}';
                 UPDATE agent_runs SET updated_at = now() WHERE id = '{active}'"
            ),
        )
        .await;

        assert_eq!(swept, vec![control]);
        assert!(waited, "the sweep never waited on the changed runs' locks");
        assert_eq!(status(pool, resumed).await, "running");
        assert_eq!(status(pool, active).await, "running");
    });
}

#[test]
fn a_terminal_gone_live_while_the_sweep_waits_keeps_the_run_and_its_terminal() {
    fixture(async |pool| {
        let (control, relaunched) = (Uuid::from_u128(501), Uuid::from_u128(502));
        seed(pool, control, running(31)).await;
        seed(pool, relaunched, running(31)).await;
        seed_terminal(pool, relaunched, "exited").await;
        let terminal = Uuid::from_u128(relaunched.as_u128() + 1_000);
        let (swept, waited) = race_the_sweep(
            pool,
            &[relaunched],
            format!("UPDATE terminals SET state = 'live' WHERE id = '{terminal}'"),
        )
        .await;

        assert_eq!(swept, vec![control]);
        assert!(
            waited,
            "the sweep never waited on the relaunched run's lock"
        );
        assert_eq!(status(pool, relaunched).await, "running");
        let client = pool.get().await.expect("terminal connection");
        let terminal_state: String = client
            .query_one("SELECT state FROM terminals WHERE id = $1", &[&terminal])
            .await
            .expect("terminal")
            .get(0);
        assert_eq!(terminal_state, "live");
    });
}
