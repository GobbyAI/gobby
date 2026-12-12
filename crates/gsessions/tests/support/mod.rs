use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

pub const SESSION: Uuid = Uuid::from_u128(0x32000000000040008000000000000001);
pub const PROJECT: Uuid = Uuid::from_u128(0x32000000000040008000000000000002);
pub const USER: Uuid = Uuid::from_u128(0x32000000000040008000000000000003);
pub const MACHINE: Uuid = Uuid::from_u128(0x32000000000040008000000000000004);
pub const MARKER: &str = "contested_terminal_expiry";

pub fn with_session<T>(status: &str, test: impl AsyncFnOnce(Pool) -> Result<T>) -> Result<T> {
    with_fixture(status, async |pool, _| test(pool).await)
}

pub fn with_fixture<T>(status: &str, test: impl AsyncFnOnce(Pool, &str) -> Result<T>) -> Result<T> {
    let url = database_url_for_tests()?;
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        r#"INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'sessions@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'sessions', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-project');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{SESSION}', 'fixture-session', '{MACHINE}', 'codex', '{PROJECT}', 9, '{status}');
         INSERT INTO session_variables (session_id, variables)
         VALUES ('{SESSION}', '{{"{MARKER}": {{"cause": "terminal_drain"}}, "keep": true}}');"#
    ))?;
    drop(client);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-sessions".into(),
                    acquire_timeout: Duration::from_secs(10),
                },
            )?;
            test(pool, database.url()).await
        });
    database.teardown()?;
    result
}
