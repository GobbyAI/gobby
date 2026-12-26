use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::events::StatusEffects;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::{AcpSession, DeleteOutcome, LifecycleError, StatusSink};

#[cfg(unix)]
mod native;

const SESSION: Uuid = Uuid::from_u128(0x32000000000040008000000000000001);
const PROJECT: Uuid = Uuid::from_u128(0x32000000000040008000000000000002);
const USER: Uuid = Uuid::from_u128(0x32000000000040008000000000000003);
const MACHINE: Uuid = Uuid::from_u128(0x32000000000040008000000000000004);
const TOKEN: &str = "0123456789abcdef";
const LIMIT: Duration = Duration::from_secs(10);
const REFERENCE: &str = "CREATE TABLE fixture_reference (session_id uuid REFERENCES sessions(id));
    INSERT INTO fixture_reference SELECT id FROM sessions;";

async fn delete(pool: &Pool, id: Uuid, sink: StatusSink) -> Result<DeleteOutcome, LifecycleError> {
    let expected = AcpSession {
        id: id.to_string(),
        project_id: PROJECT.to_string(),
        source: "grok".into(),
        session_type: "web_chat".into(),
        external_id: "fixture-session".into(),
        workspace_path: None,
        workspace_generation: 0,
        sandbox_enabled: false,
        sandbox_policy_hash: None,
        wire: Default::default(),
    };
    super::delete(pool, id, MACHINE, &expected, sink).await
}

fn fixture<T>(extra: &str, test: impl AsyncFnOnce(Arc<Pool>, Client) -> Result<T>) -> Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut admin = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut admin, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'acp-lifecycle@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'acp-fixture', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'acp-fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
         VALUES ('{SESSION}', 'fixture-session', '{MACHINE}', 'grok', '{PROJECT}', 1, 'active', 'web_chat');
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{TOKEN}', 1, 'fixture');
         {extra}"
    ))?;
    drop(admin);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (observer, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            tokio::spawn(connection);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-acp-lifecycle".into(),
                    acquire_timeout: LIMIT,
                },
            )?
            .with_fence(WriteFence::new(TOKEN, 1));
            test(Arc::new(pool), observer).await
        });
    database.teardown()?;
    result
}

fn capture() -> (StatusSink, Arc<Mutex<Vec<StatusEffects>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let sink = Arc::new(move |effect| observed.lock().unwrap().push(effect));
    (sink, events)
}

async fn status(observer: &Client) -> Result<Option<String>> {
    Ok(observer
        .query_opt("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
        .await?
        .map(|row| row.get(0)))
}

#[test]
fn successful_delete_then_actual_absence_publishes_once() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        assert!(matches!(
            delete(&pool, SESSION, sink.clone()).await,
            Ok(DeleteOutcome::Deleted)
        ));
        assert_eq!(status(&observer).await?, None);
        assert!(matches!(
            delete(&pool, SESSION, sink).await,
            Ok(DeleteOutcome::Missing)
        ));
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "session_deleted");
        assert_eq!(events[0].session_id, SESSION);
        Ok(())
    })
}

#[test]
fn delete_foreign_key_rolls_back_statement_and_expires_once_after_commit() -> Result<()> {
    fixture(REFERENCE, async |pool, observer| {
        let (sink, events) = capture();
        let outcome = delete(&pool, SESSION, sink).await;
        assert!(
            matches!(outcome, Ok(DeleteOutcome::Expired(ref wire)) if wire["status"] == "expired"),
            "the retained reference must expire the row in the same transaction: {outcome:?}"
        );
        assert_eq!(status(&observer).await?.as_deref(), Some("expired"));
        let Ok(DeleteOutcome::Expired(wire)) = outcome else {
            unreachable!("checked above");
        };
        assert_eq!(wire["id"], SESSION.to_string());
        assert_eq!(wire["external_id"], "fixture-session");
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "session_expired");
        assert_eq!(events[0].session_id, SESSION);
        Ok(())
    })
}

#[test]
fn unrelated_delete_error_does_not_expire_or_publish() -> Result<()> {
    fixture(
        "CREATE FUNCTION fixture_refuse_delete() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture refuses delete' USING ERRCODE = '23514'; END $$;
         CREATE TRIGGER refuse BEFORE DELETE ON sessions FOR EACH ROW
         EXECUTE FUNCTION fixture_refuse_delete();",
        async |pool, observer| {
            let (sink, events) = capture();
            assert!(matches!(
                delete(&pool, SESSION, sink).await,
                Err(LifecycleError::Internal)
            ));
            assert_eq!(status(&observer).await?.as_deref(), Some("active"));
            assert!(events.lock().unwrap().is_empty());
            Ok(())
        },
    )
}

#[test]
fn stale_capture_neither_mutates_nor_publishes() -> Result<()> {
    fixture(REFERENCE, async |pool, observer| {
        let capture_epoch = pool.capture_fence();
        observer
            .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
            .await?;
        pool.rebind_fence(WriteFence::new(TOKEN, 2));
        let (sink, events) = capture();
        let outcome = capture_epoch.scope(delete(&pool, SESSION, sink)).await;
        assert!(matches!(outcome, Err(LifecycleError::Internal)));
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn delete_locks_session_variables_before_the_session_row() -> Result<()> {
    fixture(REFERENCE, async |pool, observer| {
        let worker = Arc::clone(&pool);
        let (sink, events) = capture();
        let task = pool.transaction(None, async |transaction| {
            transaction.acquire_lock(&SessionVariableMutation { session_id: SESSION }).await?;
            let mut task = tokio::spawn(async move { delete(&worker, SESSION, sink).await });
            let waiting = async {
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                loop {
                    tick.tick().await;
                    let row = observer.query_one(
                        "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
                         WHERE a.datname = current_database() AND a.application_name = 'gobby-gdaemon-test-acp-lifecycle'
                         AND l.locktype = 'advisory' AND NOT l.granted)", &[]).await.unwrap();
                    if row.get::<_, bool>(0) {
                        break;
                    }
                }
            };
            let waited = tokio::time::timeout(LIMIT, async {
                tokio::select! {
                    _ = &mut task => false,
                    () = waiting => true,
                }
            }).await.expect("delete reaches the variable lock");
            assert!(waited, "delete returned before acquiring the session-variable lock");
            observer.query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT", &[&SESSION])
                .await.expect("delete holds no row lock while waiting for the variable lock");
            assert!(events.lock().unwrap().is_empty());
            Ok::<_, TransactionError>(task)
        }).await?;
        assert!(matches!(
            tokio::time::timeout(LIMIT, task).await??,
            Ok(DeleteOutcome::Expired(_))
        ));
        Ok(())
    })
}

#[test]
fn failed_expiry_publishes_nothing() -> Result<()> {
    let attempted = check_expiry_fault(
        "CREATE TRIGGER refuse BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION fixture_refuse()",
    )?;
    assert!(attempted, "the statement fault must intercept expiry");
    Ok(())
}

#[test]
fn failed_commit_publishes_nothing() -> Result<()> {
    let attempted = check_expiry_fault(
        "CREATE CONSTRAINT TRIGGER refuse AFTER UPDATE ON sessions DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION fixture_refuse()",
    )?;
    assert!(attempted, "the commit fault must intercept expiry");
    Ok(())
}

fn check_expiry_fault(trigger: &str) -> Result<bool> {
    fixture(
        &format!(
            "{REFERENCE}
            CREATE SEQUENCE fixture_attempts;
            GRANT USAGE ON SEQUENCE fixture_attempts TO gobby_daemon_runtime;
            CREATE FUNCTION fixture_refuse() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM nextval('fixture_attempts');
                RAISE EXCEPTION 'fixture refuses expiry';
            END $$;
            {trigger};"
        ),
        async |pool, observer| {
            let (sink, events) = capture();
            assert!(matches!(
                delete(&pool, SESSION, sink).await,
                Err(LifecycleError::Internal)
            ));
            let attempted: bool = observer
                .query_one("SELECT is_called FROM fixture_attempts", &[])
                .await?
                .get(0);
            assert_eq!(status(&observer).await?.as_deref(), Some("active"));
            assert!(events.lock().unwrap().is_empty());
            Ok(attempted)
        },
    )
}
