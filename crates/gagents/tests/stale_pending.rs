use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_agents::stale::fail_stale_pending_runs;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const TIMEOUT: Duration = Duration::from_secs(60 * 60);
const LONG_TIMEOUT: Duration = Duration::from_secs(1_440 * 60);

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

fn minutes_ago(minutes: u64) -> SystemTime {
    now() - Duration::from_secs(minutes * 60)
}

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
               ('50000000-0000-0000-0000-000000000001', 'stale-pending@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'stale-pending', '50000000-0000-0000-0000-000000000001'),
               ('{OTHER_MACHINE}', 'stale-pending-other', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'stale-pending');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'stale-pending-parent', '{MACHINE}', 'codex', '{PROJECT}', 1,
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
            application_name: "gobby-gdaemon-stale-pending-test".into(),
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
    created: SystemTime,
    updated: SystemTime,
    metadata: Option<&'static str>,
}

fn pending(created: SystemTime) -> Seed {
    Seed {
        machine: MACHINE,
        status: "pending",
        created,
        updated: created,
        metadata: None,
    }
}

async fn seed(pool: &Pool, run: Uuid, seed: Seed) {
    let client = pool.get().await.expect("seed connection");
    client
        .execute(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, pid,
                created_at, updated_at, resume_metadata_json)
             VALUES ($1, $2, $3, 'fixture', '', $4, 4242, $5, $6, $7::text::jsonb)",
            &[
                &run,
                &seed.machine,
                &PARENT,
                &seed.status,
                &seed.created,
                &seed.updated,
                &seed.metadata,
            ],
        )
        .await
        .expect("seed run");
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

async fn sweep(pool: &Pool) -> Vec<Uuid> {
    let mut failed = fail_stale_pending_runs(pool, MACHINE, now(), TIMEOUT, LONG_TIMEOUT)
        .await
        .expect("sweep");
    failed.sort();
    failed
}

#[derive(Debug, PartialEq)]
struct Stored {
    status: String,
    error: Option<String>,
    pid: Option<i32>,
    completed_at: Option<SystemTime>,
    updated_at: SystemTime,
}

async fn stored(pool: &Pool, run: Uuid) -> Stored {
    let client = pool.get().await.expect("read connection");
    let row = client
        .query_one(
            "SELECT status, error, pid, completed_at, updated_at FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await
        .expect("read run");
    Stored {
        status: row.get("status"),
        error: row.get("error"),
        pid: row.get("pid"),
        completed_at: row.get("completed_at"),
        updated_at: row.get("updated_at"),
    }
}

fn failed(error: &str) -> Stored {
    Stored {
        status: "error".into(),
        error: Some(error.into()),
        pid: None,
        completed_at: Some(now()),
        updated_at: now(),
    }
}

#[test]
fn an_old_pending_run_without_a_live_terminal_fails_as_never_started() {
    fixture(async |pool| {
        let (bare, unstarted) = (Uuid::from_u128(401), Uuid::from_u128(402));
        seed(pool, bare, pending(minutes_ago(61))).await;
        seed(pool, unstarted, pending(minutes_ago(61))).await;
        seed_terminal(pool, unstarted, "pending").await;

        assert_eq!(sweep(pool).await, vec![bare, unstarted]);
        assert_eq!(
            stored(pool, bare).await,
            failed("Pending run never started")
        );
        assert_eq!(
            stored(pool, unstarted).await,
            failed("Pending run never started")
        );
    });
}

#[test]
fn a_run_with_a_live_terminal_fails_only_after_the_long_timeout() {
    fixture(async |pool| {
        let (young, old) = (Uuid::from_u128(411), Uuid::from_u128(412));
        seed(pool, young, pending(minutes_ago(1_439))).await;
        seed_terminal(pool, young, "live").await;
        seed(pool, old, pending(minutes_ago(1_441))).await;
        seed_terminal(pool, old, "live").await;

        assert_eq!(sweep(pool).await, vec![old]);
        assert_eq!(
            stored(pool, old).await,
            failed("Pending terminal-initialized run never started")
        );
        assert_eq!(stored(pool, young).await.status, "pending");
    });
}

#[test]
fn a_young_pending_run_stays() {
    fixture(async |pool| {
        let (young, old) = (Uuid::from_u128(421), Uuid::from_u128(422));
        seed(pool, young, pending(minutes_ago(59))).await;
        seed(pool, old, pending(minutes_ago(61))).await;

        assert_eq!(sweep(pool).await, vec![old]);
        assert_eq!(stored(pool, young).await.status, "pending");
    });
}

#[test]
fn another_machines_pending_run_stays() {
    fixture(async |pool| {
        let (mine, theirs) = (Uuid::from_u128(431), Uuid::from_u128(432));
        seed(pool, mine, pending(minutes_ago(61))).await;
        seed(
            pool,
            theirs,
            Seed {
                machine: OTHER_MACHINE,
                ..pending(minutes_ago(61))
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![mine]);
        assert_eq!(stored(pool, theirs).await.status, "pending");
    });
}

#[test]
fn a_resume_in_flight_is_exempt_until_its_last_update_is_an_hour_old() {
    fixture(async |pool| {
        let in_flight = [
            r#"{"reconciliation_pending": true}"#,
            r#"{"daemon_stop_resume_phase": "prepared"}"#,
            r#"{"daemon_stop_resume_phase": "launch_requested"}"#,
            r#"{"daemon_stop_resume_phase": "runtime_persisted"}"#,
        ];
        let mut exempt = Vec::new();
        let mut expired = Vec::new();
        for (index, metadata) in (0u128..).zip(in_flight) {
            let (fresh, stale) = (
                Uuid::from_u128(440 + 2 * index),
                Uuid::from_u128(441 + 2 * index),
            );
            for (run, updated, list) in [
                (fresh, minutes_ago(59), &mut exempt),
                (stale, minutes_ago(61), &mut expired),
            ] {
                let seeded = Seed {
                    updated,
                    metadata: Some(metadata),
                    ..pending(minutes_ago(120))
                };
                seed(pool, run, seeded).await;
                list.push(run);
            }
        }

        assert_eq!(sweep(pool).await, expired);
        for run in exempt {
            assert_eq!(stored(pool, run).await.status, "pending");
        }
    });
}

#[test]
fn a_running_run_is_not_touched() {
    fixture(async |pool| {
        let (waiting, running) = (Uuid::from_u128(451), Uuid::from_u128(452));
        seed(pool, waiting, pending(minutes_ago(61))).await;
        seed(
            pool,
            running,
            Seed {
                status: "running",
                ..pending(minutes_ago(61))
            },
        )
        .await;

        assert_eq!(sweep(pool).await, vec![waiting]);
        let untouched = stored(pool, running).await;
        assert_eq!(
            untouched,
            Stored {
                status: "running".into(),
                error: None,
                pid: Some(4242),
                completed_at: None,
                updated_at: minutes_ago(61),
            }
        );
    });
}
