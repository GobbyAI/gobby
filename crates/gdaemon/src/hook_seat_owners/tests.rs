use std::time::Duration;

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};

use super::*;

const HUB: &str = "81f60000-0000-4000-8000-000000000001";
const FOREIGN: &str = "81f60000-0000-4000-8000-000000000002";

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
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
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('81f60000-0000-4000-8000-000000000003', 'seat-reader@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('81f60000-0000-4000-8000-000000000001', '81f60000-0000-4000-8000-000000000003'),
            ('81f60000-0000-4000-8000-000000000002', '81f60000-0000-4000-8000-000000000003');
         INSERT INTO projects (id, name) VALUES
            ('81f60000-0000-4000-8000-000000000004', 'seat-ownership-fixture');
         INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type,
             created_at, terminal_context)
         SELECT id::uuid, external_id, machine_id::uuid, source,
                '81f60000-0000-4000-8000-000000000004'::uuid, 'expired', session_type,
                to_timestamp(created_at), context::jsonb
         FROM (VALUES
           ('81f60000-0000-4000-8000-000000000005', 'recorded',
            '81f60000-0000-4000-8000-000000000001', 'codex', 'terminal', 1001,
            '{\"parent_pid\":81,\"parent_create_time\":1000}'),
           ('81f60000-0000-4000-8000-000000000006', 'possibly-unrecorded',
            '81f60000-0000-4000-8000-000000000001', 'codex', 'terminal', 1004, '{}'),
           ('81f60000-0000-4000-8000-000000000007', 'uncertain-birth',
            '81f60000-0000-4000-8000-000000000001', 'codex', 'terminal', 2001,
            '{\"parent_pid\":83,\"parent_create_time\":\"unknown\"}'),
           ('81f60000-0000-4000-8000-000000000008', 'foreign',
            '81f60000-0000-4000-8000-000000000002', 'codex', 'terminal', 2001,
            '{\"parent_pid\":84,\"parent_create_time\":2000}'),
           ('81f60000-0000-4000-8000-000000000009', 'web-chat',
            '81f60000-0000-4000-8000-000000000001', 'codex', 'web_chat', 2001,
            '{\"parent_pid\":84,\"parent_create_time\":2000}'),
           ('81f60000-0000-4000-8000-00000000000a', 'other-source',
            '81f60000-0000-4000-8000-000000000001', 'claude', 'terminal', 2001,
            '{\"parent_pid\":84,\"parent_create_time\":2000}'),
           ('81f60000-0000-4000-8000-00000000000b', 'recycled-pid',
            '81f60000-0000-4000-8000-000000000001', 'codex', 'terminal', 2001,
            '{\"parent_pid\":84,\"parent_create_time\":1999}')
         ) AS fixture(id, external_id, machine_id, source, session_type, created_at, context);",
    )?;
    Ok(database)
}

#[test]
fn seat_search_database_classifies_only_local_codex_terminal_owners() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-seat-owners-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let owner = HubSeatOwners::new(&pool, Uuid::parse_str(HUB)?);
            assert_eq!(
                owner.seat_owner(HUB, 81, 1000.5).await?,
                SeatOwner::Recorded
            );
            assert_eq!(
                owner.seat_owner(HUB, 82, 1003.0).await?,
                SeatOwner::Possible
            );
            assert_eq!(owner.seat_owner(HUB, 82, 1004.0).await?, SeatOwner::None);
            assert_eq!(
                owner.seat_owner(HUB, 83, 2000.0).await?,
                SeatOwner::Possible
            );
            assert_eq!(owner.seat_owner(HUB, 84, 2000.0).await?, SeatOwner::None);
            assert_eq!(
                owner.seat_owner(FOREIGN, 84, 2000.0).await,
                Err(DispatchError::CallerScopeRefused)
            );
            Ok::<(), anyhow::Error>(())
        })?;
    Ok(())
}
