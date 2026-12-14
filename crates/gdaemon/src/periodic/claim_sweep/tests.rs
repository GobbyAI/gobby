use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_postgres::NoTls;

use super::*;

const ENABLED: &str = "system_loops.automation.enabled";
const UNREACHABLE: &str = "postgresql://claim-sweep-test:synthetic-password@127.0.0.1:1/x";
const FENCE: &str = "claim-sweep-fixture";
const STALE_TASK: &str = "50000000-0000-4000-8000-000000000001";
const LIVE_TASK: &str = "50000000-0000-4000-8000-000000000002";
const LIVE_OWNER: &str = "40000000-0000-4000-8000-000000000002";

fn capture(value: Value) -> AttemptContext {
    AttemptContext {
        epoch: ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([(ENABLED.to_owned(), value)])),
        },
        utc_anchor: std::time::SystemTime::now(),
    }
}

async fn run_unreachable(value: Option<Value>) -> Result<NativeOutcome> {
    let home = tempfile::tempdir()?;
    let attempt = value.map(capture);
    let native = step(&NativeContext {
        database_url: UNREACHABLE,
        home: home.path(),
        fence: None,
        family: None,
        clock: None,
    })?;
    let (_stop, stopped) = watch::channel(false);
    Ok(native
        .run_attempt(NativeStop(stopped), attempt.as_ref())
        .await)
}

#[tokio::test]
async fn disabled_claim_sweep_needs_no_database() -> Result<()> {
    assert_eq!(
        run_unreachable(Some(json!(false))).await?,
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: None,
        }
    );
    Ok(())
}

#[tokio::test]
async fn enabled_claim_sweep_reports_database_failure_without_credentials() -> Result<()> {
    let outcome = run_unreachable(Some(json!(true))).await?;
    assert!(!outcome.ok);
    assert_eq!(outcome.count, None);
    let error = outcome.error.expect("enabled sweep reports the failure");
    assert!(!error.is_empty());
    assert!(!error.contains("synthetic-password"));
    Ok(())
}

#[tokio::test]
async fn claim_sweep_defaults_enabled_without_config_epoch() -> Result<()> {
    let outcome = run_unreachable(None).await?;
    assert!(!outcome.ok);
    assert_eq!(outcome.count, None);
    assert!(outcome.error.is_some_and(|error| !error.is_empty()));
    Ok(())
}

#[tokio::test]
async fn nonboolean_claim_sweep_setting_skips_release() -> Result<()> {
    assert_eq!(
        run_unreachable(Some(json!("false"))).await?,
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: None,
        }
    );
    Ok(())
}

#[test]
#[allow(clippy::print_stderr)]
fn enabled_claim_sweep_releases_stale_and_keeps_live_claim() -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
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
    )?;
    let home = tempfile::tempdir()?;
    let attempt = capture(json!(true));
    let fence = WriteFence::new(FENCE, 1);
    let result: Result<()> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            client.execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')", &[&FENCE]
            ).await?;
            client.batch_execute(
                "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'claim-sweep@example.invalid', 'sweep fixture', 'unused') RETURNING id)
                 INSERT INTO machines (id, owner_user_id) SELECT '30000000-0000-4000-8000-000000000001', id FROM owner;
                 INSERT INTO projects (id, name) VALUES ('10000000-0000-4000-8000-000000000001', 'sweep fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('40000000-0000-4000-8000-000000000001', 'stale', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 1, 'expired'),
                        ('40000000-0000-4000-8000-000000000002', 'live', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 2, 'active');
                 INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id)
                 VALUES ('50000000-0000-4000-8000-000000000001', '10000000-0000-4000-8000-000000000001', 'stale claim', 1, '1', '40000000-0000-4000-8000-000000000001'),
                        ('50000000-0000-4000-8000-000000000002', '10000000-0000-4000-8000-000000000001', 'live claim', 2, '2', '40000000-0000-4000-8000-000000000002');"
            ).await?;
            let native = step(&NativeContext {
                database_url: database.url(),
                home: home.path(),
                fence: Some(&fence),
                family: None,
                clock: None,
            })?;
            let (_stop, stopped) = watch::channel(false);
            let outcome = native.run_attempt(NativeStop(stopped), Some(&attempt)).await;
            assert!(outcome.ok, "claim sweep failed: {:?}", outcome.error);
            assert_eq!(outcome.error, None);
            assert_eq!(outcome.next_delay, None);
            let stale: Option<String> = client.query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid", &[&STALE_TASK],
            ).await?.get(0);
            let live: Option<String> = client.query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid", &[&LIVE_TASK],
            ).await?.get(0);
            assert_eq!(stale, None);
            assert_eq!(live.as_deref(), Some(LIVE_OWNER));
            assert_eq!(outcome.count, Some(1));
            drop(native);
            drop(client);
            connection.await??;
            Ok(())
        });
    database.teardown()?;
    result
}
