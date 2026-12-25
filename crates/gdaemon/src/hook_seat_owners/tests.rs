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

fn pool(database: &RunDatabase) -> anyhow::Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-seat-owners-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

/// Q1 of plan 27203 (FAIL at RED on the live row). Any other Codex row of this machine that
/// records the TUI owns it, whatever its status, and one that may record it is a possible owner.
/// Only the thread's own row is left out. A failed read is an error, never "no owner".
#[test]
fn another_codex_row_of_any_status_owns_the_tui() -> anyhow::Result<()> {
    let database = database()?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type,
             created_at, terminal_context)
         SELECT ('81f60000-0000-4000-8000-0000000000' || suffix)::uuid, 'thread-' || suffix,
                ('81f60000-0000-4000-8000-00000000000' || machine)::uuid, 'codex',
                '81f60000-0000-4000-8000-000000000004'::uuid, status, 'terminal',
                to_timestamp(created_at), context::jsonb
         FROM (VALUES
           ('20', '1', 'active', 3001, '{\"parent_pid\":90,\"parent_create_time\":5000}'),
           ('21', '1', 'active', 3001, '{\"parent_pid\":91,\"parent_create_time\":5000}'),
           ('22', '1', 'expired', 3001, '{\"parent_pid\":92,\"parent_create_time\":5000}'),
           ('23', '1', 'expired', 3001, '{\"parent_pid\":93}'),
           ('24', '1', 'expired', 3001, '{\"parent_pid\":94,\"parent_create_time\":\"unknown\"}'),
           ('25', '1', 'expired', 4001, '{}'),
           ('26', '2', 'active', 5001, '{\"parent_pid\":96,\"parent_create_time\":5000}')
         ) AS fixture(suffix, machine, status, created_at, context);",
    )?;
    let row = |suffix: u32| format!("81f60000-0000-4000-8000-0000000000{suffix}").parse::<Uuid>();
    let (own, live, unseated) = (row(20)?, row(21)?, row(25)?);
    let cases = [
        ("a live row", own, 91, 5000.5, SeatOwner::Recorded),
        ("an ended row", own, 92, 5000.0, SeatOwner::Recorded),
        ("the pid reused", own, 91, 5002.0, SeatOwner::None),
        ("no recorded birth", own, 93, 5000.0, SeatOwner::Possible),
        ("an unreadable birth", own, 94, 5000.0, SeatOwner::Possible),
        (
            "a later row without a TUI",
            own,
            95,
            4000.0,
            SeatOwner::Possible,
        ),
        (
            "an earlier row without a TUI",
            own,
            95,
            4002.0,
            SeatOwner::None,
        ),
        (
            "the thread's own later row",
            unseated,
            95,
            4000.0,
            SeatOwner::None,
        ),
        ("the thread's own TUI", own, 90, 5000.0, SeatOwner::None),
        (
            "the same TUI, for another thread",
            live,
            90,
            5000.0,
            SeatOwner::Recorded,
        ),
        ("a row of another machine", own, 96, 5000.0, SeatOwner::None),
    ];
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(&database)?;
            let owners = HubSeatOwners::new(&pool, Uuid::parse_str(HUB)?);
            for (case, thread, pid, birth, expected) in cases {
                let owner = owners.other_owner(thread, pid, birth).await?;
                assert_eq!(owner, expected, "{case}");
            }
            Ok::<(), anyhow::Error>(())
        })?;

    client.batch_execute("ALTER TABLE sessions RENAME TO sessions_unreadable")?;
    let unread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(&database)?;
            let owners = HubSeatOwners::new(&pool, Uuid::parse_str(HUB)?);
            Ok::<_, anyhow::Error>(owners.other_owner(own, 95, 5000.0).await)
        })?;
    assert_eq!(unread, Err(DispatchError::SeamUnavailable));
    Ok(())
}

#[test]
fn seat_search_database_classifies_only_local_codex_terminal_owners() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(&database)?;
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
