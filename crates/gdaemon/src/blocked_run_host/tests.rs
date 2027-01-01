//! The facts of a blocked run's ending, over rows on the isolated test hub. No row reaches a
//! gterm host or a real process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::blocked_run::{BlockedRunFacts, BlockedRunHost};
use gobby_agents::effects::EffectFailure;
use gobby_agents::termination::SandboxViolations;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::group::System;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::{SpawnOwners, Uncertain};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

use super::DaemonBlockedRuns;
use crate::run_terminal::{GtermRunHost, RunTerminals};

const USER: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000001);
const HUB: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000002);
const NODE: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000003);
const PROJECT: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000004);
const PARENT: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000005);
const CHILD: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000006);
const RUN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000007);
const MISSING_RUN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000008);
const TERMINAL: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000009);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000a);

fn no_fingerprint(_pid: u32) -> Option<u64> {
    None
}

/// Answers every in-doubt question the same way, and records the terminals asked about.
struct Spawns {
    answer: Option<Vec<Uuid>>,
    asked: Arc<Mutex<Vec<Uuid>>>,
}

impl SpawnOwners for Spawns {
    async fn workspace_spawns_in_flight(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        panic!("an ending asks about no workspace");
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        self.asked.lock().expect("asked").extend(ids);
        self.answer.clone().ok_or(Uncertain)
    }
}

struct Hub {
    database: RunDatabase,
    home: tempfile::TempDir,
    pool: Arc<Pool>,
}

/// A running run of this machine with stored counters 3 and 4, and no terminal.
async fn hub() -> Result<Hub> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-blocked-run-host-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let hub = Hub {
        database,
        home: tempfile::tempdir()?,
        pool,
    };
    sql(
        &hub,
        &format!(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'blocked-run-host@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{HUB}', 'blocked-hub', '{USER}'),
                 ('{NODE}', 'blocked-node', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'blocked-run-host');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 session_type, status)
             VALUES
                 ('{PARENT}', 'blocked-parent', '{HUB}', 'claude', '{PROJECT}', 1,
                  'terminal', 'active'),
                 ('{CHILD}', 'blocked-child', '{HUB}', 'claude', '{PROJECT}', 2,
                  'terminal', 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, started_at, tool_calls_count, turns_used)
             VALUES ('{RUN}', '{HUB}', '{PARENT}', '{CHILD}', 'claude', 'fixture', 'running',
                 now(), 3, 4);
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';"
        ),
    )
    .await?;
    Ok(hub)
}

/// Runs statements as the run database's owner.
async fn sql(hub: &Hub, statements: &str) -> Result<()> {
    let (url, statements) = (hub.database.url().to_owned(), statements.to_owned());
    tokio::task::spawn_blocking(move || {
        Ok(connect_readwrite_without_grant(&url)?.batch_execute(&statements)?)
    })
    .await?
}

/// Gives the run a native terminal.
async fn with_terminal(hub: &Hub) -> Result<()> {
    sql(
        hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'exited', 'spawn-{TERMINAL}', '{HUB}',
                 '{PROJECT}', '{CHILD}', '{RUN}', '{{\"host_terminal_id\": \"ht-27238\"}}'::jsonb,
                 'native:epoch-27238:ht-27238', 'epoch-27238');
             UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUN}'"
        ),
    )
    .await
}

/// The run's facts with `answer` as the spawn owners' answer, and the terminals they were
/// asked about.
async fn read(
    hub: &Hub,
    run_id: Uuid,
    answer: Option<Vec<Uuid>>,
) -> (Result<BlockedRunFacts, EffectFailure>, Vec<Uuid>) {
    let host = GtermRunHost::with_fingerprint(
        Arc::clone(&hub.pool),
        hub.home.path().to_path_buf(),
        HUB,
        no_fingerprint,
    );
    let asked = Arc::<Mutex<Vec<Uuid>>>::default();
    let runs = DaemonBlockedRuns::new(
        Arc::clone(&hub.pool),
        HUB,
        hub.home.path().to_path_buf(),
        RunTerminals::new(Arc::clone(&hub.pool), Arc::new(host), Arc::new(System)),
        Spawns {
            answer,
            asked: Arc::clone(&asked),
        },
    );
    let facts = runs.facts(run_id).await;
    let asked = asked.lock().expect("asked").clone();
    (facts, asked)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_a_terminal_answers_pythons_zero_counters_and_asks_no_owner() -> Result<()> {
    let hub = hub().await?;

    let (facts, asked) = read(&hub, RUN, None).await;

    let facts = facts.expect("the run's facts");
    assert_eq!(facts.machine_id, HUB);
    assert!(facts.terminal.is_none());
    assert_eq!(
        facts.counters,
        [0, 0],
        "Python fails the run without counts"
    );
    assert_eq!(facts.sandbox_violations, None);
    assert_eq!(facts.held_terminals, Vec::<Uuid>::new());
    assert_eq!(asked, Vec::<Uuid>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_terminal_is_held_only_while_its_spawn_is_in_doubt() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;

    for held in [Vec::new(), vec![TERMINAL]] {
        let (facts, asked) = read(&hub, RUN, Some(held.clone())).await;

        let facts = facts.expect("the run's facts");
        assert!(
            facts
                .terminal
                .is_some_and(|(terminal, _)| terminal == TERMINAL),
            "the run's terminal can be stopped"
        );
        assert_eq!(facts.held_terminals, held);
        assert_eq!(
            asked,
            [TERMINAL],
            "only the run's own terminal is asked about"
        );
    }
    Ok(())
}

/// An owner that cannot answer, or answers about a terminal nobody asked for, gives no facts,
/// so the ending does not start and the refusal stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unproven_spawn_answer_gives_no_facts() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;

    for answer in [None, Some(vec![OTHER_TERMINAL])] {
        let (facts, asked) = read(&hub, RUN, answer).await;
        assert!(facts.is_err());
        assert_eq!(asked, [TERMINAL]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_violation_log_is_counted() -> Result<()> {
    let hub = hub().await?;
    let logs = hub.home.path().join("logs/sandbox-violations");
    std::fs::create_dir_all(&logs)?;
    let log = logs.join("fixture.log");
    std::fs::write(&log, "first\n\nsecond\n")?;
    let metadata = json!({"sandbox": {"retained_violation_path": log}});
    sql(
        &hub,
        &format!(
            "UPDATE agent_runs SET resume_metadata_json = '{metadata}'::jsonb WHERE id = '{RUN}'"
        ),
    )
    .await?;

    let (facts, _) = read(&hub, RUN, Some(Vec::new())).await;

    assert_eq!(
        facts.expect("the run's facts").sandbox_violations,
        Some(SandboxViolations {
            count: 2,
            truncated: false,
        })
    );
    Ok(())
}

/// A run that does not exist and a run of another machine give no facts, and no owner is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_foreign_run_gives_no_facts() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;
    let (missing, asked) = read(&hub, MISSING_RUN, Some(Vec::new())).await;
    assert!(missing.is_err());
    assert_eq!(asked, Vec::<Uuid>::new());

    sql(
        &hub,
        &format!("UPDATE agent_runs SET machine_id = '{NODE}' WHERE id = '{RUN}'"),
    )
    .await?;
    let (foreign, asked) = read(&hub, RUN, Some(Vec::new())).await;
    assert!(foreign.is_err());
    assert_eq!(asked, Vec::<Uuid>::new());
    Ok(())
}
