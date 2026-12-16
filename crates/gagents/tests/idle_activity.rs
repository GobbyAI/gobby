//! The idle check's recency read, against Python's
//! `src/gobby/agents/idle_check_handler.py` (510-529): the session row's `updated_at` and the
//! process-local activity pulse, each judged against the caller's idle timeout.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::idle_activity::{SessionActivity, session_activity};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::activity_pulse::ActivityPulse;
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
/// This machine, row updated one minute before `now`.
const FRESH: Uuid = Uuid::from_u128(10);
/// This machine, row updated two hours before `now`.
const QUIET: Uuid = Uuid::from_u128(11);
/// Another machine, row updated one minute before `now`; its pulse is never read here.
const REMOTE_SESSION: Uuid = Uuid::from_u128(12);

const TIMEOUT: Duration = Duration::from_secs(10 * 60);

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
}

fn minutes_before_now(minutes: i64) -> DateTime<Utc> {
    now() - chrono::Duration::minutes(minutes)
}

struct Fixture {
    pool: Arc<Pool>,
    _database: RunDatabase,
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
                 VALUES ($1, 'idle-activity@example.invalid', 'idle activity', 'fixture')",
                &[&OWNER],
            )?;
            for machine in [MACHINE, REMOTE] {
                db.execute(
                    "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                    &[&machine, &OWNER],
                )?;
            }
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'idle-activity')",
                &[&PROJECT],
            )?;
            for (id, machine, updated_at) in [
                (FRESH, MACHINE, minutes_before_now(1)),
                (QUIET, MACHINE, minutes_before_now(120)),
                (REMOTE_SESSION, REMOTE, minutes_before_now(1)),
            ] {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           created_at, updated_at)
                     VALUES ($1, $2, $3, 'test', $4, $5, $5)",
                    &[&id, &id.to_string(), &machine, &PROJECT, &updated_at],
                )?;
            }
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-idle-activity-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self {
                pool: Arc::new(pool),
                _database: database,
            })
        })
        .await?
    }

    async fn read(&self, pulse: &ActivityPulse, session: Uuid) -> TestResult<SessionActivity> {
        Ok(session_activity(&self.pool, pulse, MACHINE, session, TIMEOUT, now()).await?)
    }
}

#[tokio::test]
async fn a_session_row_updated_inside_the_timeout_is_recent() -> TestResult {
    let fixture = Fixture::open().await?;
    let activity = fixture.read(&ActivityPulse::default(), FRESH).await?;
    assert_eq!(
        activity,
        SessionActivity {
            last: Some(minutes_before_now(1)),
            recent: true,
            stale: false,
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_session_row_updated_past_the_timeout_with_no_pulse_is_stale() -> TestResult {
    let fixture = Fixture::open().await?;
    let activity = fixture.read(&ActivityPulse::default(), QUIET).await?;
    assert_eq!(
        activity,
        SessionActivity {
            last: Some(minutes_before_now(120)),
            recent: false,
            stale: true,
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_fresh_pulse_makes_a_stale_row_recent_and_is_the_last_activity() -> TestResult {
    let fixture = Fixture::open().await?;
    let pulse = ActivityPulse::default();
    pulse.record(&QUIET.to_string(), minutes_before_now(1));
    let activity = fixture.read(&pulse, QUIET).await?;
    assert_eq!(
        activity,
        SessionActivity {
            last: Some(minutes_before_now(1)),
            recent: true,
            stale: true,
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_pulse_past_the_timeout_leaves_a_stale_row_not_recent() -> TestResult {
    let fixture = Fixture::open().await?;
    let pulse = ActivityPulse::default();
    pulse.record(&QUIET.to_string(), minutes_before_now(30));
    let activity = fixture.read(&pulse, QUIET).await?;
    assert_eq!(
        activity,
        SessionActivity {
            last: Some(minutes_before_now(30)),
            recent: false,
            stale: true,
        }
    );
    Ok(())
}

#[tokio::test]
async fn another_machines_session_row_is_never_read() -> TestResult {
    let fixture = Fixture::open().await?;
    let pulse = ActivityPulse::default();
    pulse.record(&REMOTE_SESSION.to_string(), minutes_before_now(1));
    let activity = fixture.read(&pulse, REMOTE_SESSION).await?;
    assert_eq!(activity, SessionActivity::default());
    Ok(())
}
