//! Recovering a session's agent run for hook activation, against Python's
//! `src/gobby/hooks/session_activation.py` (407-431). Stricter than Python on purpose: every
//! read is confined to this machine, and a hint that names no run bound to the session falls
//! through to the session-link read instead of reading as absent.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::session_port::{
    AgentRunLookup, LookupFailure, RecoveredAgentRun, recover_agent_run,
};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MACHINE: Uuid = Uuid::from_u128(1);
const REMOTE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const OWNER: Uuid = Uuid::from_u128(4);
const PARENT: Uuid = Uuid::from_u128(10);
/// The child session of two runs on this machine and one on another machine.
const CHILD: Uuid = Uuid::from_u128(11);
/// Claimed by one run on this machine.
const CLAIMED: Uuid = Uuid::from_u128(12);
/// The child session of one run on this machine.
const OTHER: Uuid = Uuid::from_u128(13);
/// Bound to no run.
const LONE: Uuid = Uuid::from_u128(14);
/// `CHILD`'s earlier run on this machine.
const OLDER: Uuid = Uuid::from_u128(100);
/// `CHILD`'s most recently updated run on this machine.
const NEWER: Uuid = Uuid::from_u128(101);
/// `CHILD`'s run on another machine, updated after both local runs.
const FOREIGN: Uuid = Uuid::from_u128(102);
/// The run that claimed `CLAIMED`.
const CLAIMING: Uuid = Uuid::from_u128(103);
/// `OTHER`'s run.
const OTHERS_RUN: Uuid = Uuid::from_u128(104);

/// Run id, machine, child session, claimed session, name stem, and update time.
type SeededRun = (
    Uuid,
    Uuid,
    Option<Uuid>,
    Option<Uuid>,
    &'static str,
    DateTime<Utc>,
);

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap()
}

fn found(id: Uuid, name: &str) -> AgentRunLookup {
    AgentRunLookup::Found(RecoveredAgentRun {
        id,
        workflow_name: Some(format!("{name}-workflow")),
        agent_name: Some(format!("{name}-agent")),
        prompt: Some(format!("{name}-prompt")),
    })
}

struct Fixture {
    pool: Pool,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        tokio::task::spawn_blocking(move || -> TestResult<Self> {
            let identity = schema_identity();
            let database = start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut db = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut db, "public")?.apply()?;
                    Ok(())
                },
            )?;
            let mut db = connect_readwrite_without_grant(database.url())?;
            db.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'recover-run@example.invalid', 'recover run', 'fixture')",
                &[&OWNER],
            )?;
            for machine in [MACHINE, REMOTE] {
                db.execute(
                    "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                    &[&machine, &OWNER],
                )?;
            }
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'recover-run')",
                &[&PROJECT],
            )?;
            for id in [PARENT, CHILD, CLAIMED, OTHER, LONE] {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                     VALUES ($1, $2, $3, 'test', $4)",
                    &[&id, &id.to_string(), &MACHINE, &PROJECT],
                )?;
            }
            let runs: [SeededRun; 5] = [
                (OLDER, MACHINE, Some(CHILD), None, "older", at(1)),
                (NEWER, MACHINE, Some(CHILD), None, "newer", at(5)),
                (FOREIGN, REMOTE, Some(CHILD), None, "foreign", at(9)),
                (CLAIMING, MACHINE, None, Some(CLAIMED), "claiming", at(2)),
                (OTHERS_RUN, MACHINE, Some(OTHER), None, "others", at(3)),
            ];
            for (id, machine, child, claimed, name, updated_at) in runs {
                db.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             claimed_session_id, provider, workflow_name,
                                             agent_name, prompt, status, created_at, updated_at)
                     VALUES ($1, $2, $3, $4, $5, 'fixture', $6 || '-workflow', $6 || '-agent',
                             $6 || '-prompt', 'running', $7, $7)",
                    &[&id, &machine, &PARENT, &child, &claimed, &name, &updated_at],
                )?;
            }
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-recover-run-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self { pool, database })
        })
        .await?
    }

    async fn lookup(&self, session: Uuid, hint: Option<Uuid>) -> AgentRunLookup {
        recover_agent_run(&self.pool, MACHINE, session, hint).await
    }
}

#[tokio::test]
async fn the_link_read_returns_this_machines_most_recently_updated_run() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(fixture.lookup(CHILD, None).await, found(NEWER, "newer"));
    Ok(())
}

#[tokio::test]
async fn a_hint_naming_a_run_of_the_session_returns_that_run() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        fixture.lookup(CHILD, Some(OLDER)).await,
        found(OLDER, "older")
    );
    Ok(())
}

#[tokio::test]
async fn a_claimed_session_is_bound_by_hint_and_by_link() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        fixture.lookup(CLAIMED, Some(CLAIMING)).await,
        found(CLAIMING, "claiming")
    );
    assert_eq!(
        fixture.lookup(CLAIMED, None).await,
        found(CLAIMING, "claiming")
    );
    Ok(())
}

#[tokio::test]
async fn a_hint_naming_another_sessions_run_falls_through_to_the_link_read() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        fixture.lookup(CHILD, Some(OTHERS_RUN)).await,
        found(NEWER, "newer")
    );
    Ok(())
}

#[tokio::test]
async fn a_hint_naming_another_machines_run_falls_through_to_the_link_read() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        fixture.lookup(CHILD, Some(FOREIGN)).await,
        found(NEWER, "newer")
    );
    Ok(())
}

#[tokio::test]
async fn a_session_bound_to_no_run_is_confirmed_absent() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        fixture.lookup(LONE, Some(OTHERS_RUN)).await,
        AgentRunLookup::ConfirmedAbsent
    );
    assert_eq!(
        fixture.lookup(LONE, None).await,
        AgentRunLookup::ConfirmedAbsent
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_read_is_unavailable_never_absent() -> TestResult {
    let fixture = Fixture::open().await?;
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> TestResult {
        connect_readwrite_without_grant(&url)?
            .batch_execute("ALTER TABLE agent_runs RENAME TO agent_runs_unreadable")?;
        Ok(())
    })
    .await??;
    assert_eq!(
        fixture.lookup(LONE, None).await,
        AgentRunLookup::Unavailable(LookupFailure::Storage)
    );
    Ok(())
}
