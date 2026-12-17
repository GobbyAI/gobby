use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::SessionSource;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const MACHINE: &str = "7c310000-0000-4000-8000-000000000002";
const PROJECT: &str = "7c310000-0000-4000-8000-000000000003";
const FOREIGN: &str = "7c310000-0000-4000-8000-000000000004";
/// Further projects, so rows that share a thread still fit the sessions unique index.
const PROJECTS: [&str; 4] = [
    "7c310000-0000-4000-8000-000000000005",
    "7c310000-0000-4000-8000-000000000006",
    "7c310000-0000-4000-8000-000000000007",
    "7c310000-0000-4000-8000-000000000008",
];

const CLI: StartupPin = StartupPin {
    cli_pid: 701,
    cli_create_time: 1234.5,
};
const OTHER_CLI: StartupPin = StartupPin {
    cli_pid: 702,
    cli_create_time: 2345.5,
};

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
            ('7c310000-0000-4000-8000-000000000001', 'cli-claim-owner@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('7c310000-0000-4000-8000-000000000002', '7c310000-0000-4000-8000-000000000001'),
            ('7c310000-0000-4000-8000-000000000004', '7c310000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES
            ('7c310000-0000-4000-8000-000000000003', 'cli-claim-fixture'),
            ('7c310000-0000-4000-8000-000000000005', 'cli-claim-fixture-2'),
            ('7c310000-0000-4000-8000-000000000006', 'cli-claim-fixture-3'),
            ('7c310000-0000-4000-8000-000000000007', 'cli-claim-fixture-4'),
            ('7c310000-0000-4000-8000-000000000008', 'cli-claim-fixture-5');",
    )?;
    Ok(database)
}

fn key(external_id: &str) -> StartupKey<'_> {
    StartupKey {
        machine_id: MACHINE,
        source: SessionSource::Codex,
        external_id,
    }
}

fn owner(pin: StartupPin) -> Value {
    json!({"parent_pid": pin.cli_pid, "parent_create_time": pin.cli_create_time})
}

/// One Codex session row, created `age` seconds before now.
struct Row<'a> {
    external_id: &'a str,
    machine: &'a str,
    project: &'a str,
    status: &'a str,
    session_type: &'a str,
    terminal_context: Value,
    age: i32,
}

impl<'a> Row<'a> {
    fn terminal(external_id: &'a str, status: &'a str, terminal_context: Value) -> Self {
        Self {
            external_id,
            machine: MACHINE,
            project: PROJECT,
            status,
            session_type: "terminal",
            terminal_context,
            age: 0,
        }
    }

    fn aged(self, age: i32) -> Self {
        Self { age, ..self }
    }

    fn in_project(self, project: &'a str) -> Self {
        Self { project, ..self }
    }
}

async fn insert(pool: &Pool, row: Row<'_>) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, status, session_type,
                  terminal_context, created_at)
             VALUES ($1, $2, $3::text::uuid, 'codex', $4::text::uuid, $5, $6, $7,
                     clock_timestamp() - make_interval(secs => $8::int))",
            &[
                &id,
                &row.external_id,
                &row.machine,
                &row.project,
                &row.status,
                &row.session_type,
                &row.terminal_context,
                &row.age,
            ],
        )
        .await?;
    Ok(id)
}

async fn mark(
    pool: &Pool,
    machine: &str,
    external_id: &str,
    pin: Option<StartupPin>,
) -> anyhow::Result<()> {
    let cli_pid = pin.map(|pin| i32::try_from(pin.cli_pid)).transpose()?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_startup_marks
                 (machine_id, source, external_id, cli_pid, cli_create_time)
             VALUES ($1, 'codex', $2, $3, $4)",
            &[
                &machine,
                &external_id,
                &cli_pid,
                &pin.map(|pin| pin.cli_create_time),
            ],
        )
        .await?;
    Ok(())
}

type StoredMark = (Option<i32>, Option<f64>, String);

/// The stored pin and creation time of a mark, read outside the owner.
async fn stored_mark(
    pool: &Pool,
    machine: &str,
    external_id: &str,
) -> anyhow::Result<Option<StoredMark>> {
    Ok(pool
        .get()
        .await?
        .query_opt(
            "SELECT cli_pid, cli_create_time, created_at::text FROM session_startup_marks
             WHERE machine_id = $1 AND source = 'codex' AND external_id = $2",
            &[&machine, &external_id],
        )
        .await?
        .map(|row| (row.get(0), row.get(1), row.get(2))))
}

async fn terminal_context(pool: &Pool, id: Uuid) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT terminal_context FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?
        .get(0))
}

fn with_pool<F>(test: F) -> anyhow::Result<()>
where
    F: AsyncFnOnce(&Pool) -> anyhow::Result<()>,
{
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-cli-claim-store-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(&pool).await
        })
}

#[test]
fn live_terminal_reads_the_newest_live_terminal_row_on_the_machine() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let thread = "live-thread";
        let live = insert(pool, Row::terminal(thread, "idle", owner(CLI)).aged(30)).await?;
        let older = Row::terminal(thread, "active", owner(CLI)).aged(60);
        insert(pool, older.in_project(PROJECTS[0])).await?;
        insert(
            pool,
            Row::terminal(thread, "expired", owner(OTHER_CLI))
                .aged(10)
                .in_project(PROJECTS[1]),
        )
        .await?;
        insert(
            pool,
            Row::terminal(thread, "deleted", owner(OTHER_CLI))
                .aged(5)
                .in_project(PROJECTS[2]),
        )
        .await?;
        let web_chat = Row {
            session_type: "web_chat",
            ..Row::terminal(thread, "active", owner(OTHER_CLI))
        };
        insert(pool, web_chat.aged(1)).await?;
        let foreign = Row {
            machine: FOREIGN,
            ..Row::terminal(thread, "active", owner(OTHER_CLI))
        };
        insert(pool, foreign.in_project(PROJECTS[3])).await?;
        let store = HookCliClaimStore::new(pool);
        assert_eq!(
            store.live_terminal(key(thread)).await?,
            Some(TerminalOwner {
                session_id: live.to_string(),
                owner_pid: Some(CLI.cli_pid),
                owner_create_time: Some(json!(1234.5)),
            })
        );
        assert_eq!(store.live_terminal(key("no-such-thread")).await?, None);
        Ok(())
    })
}

#[test]
fn live_terminal_reports_an_owner_only_for_an_integer_pid() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        let cases = [
            (
                "bool-pid",
                json!({"parent_pid": true, "parent_create_time": 1.5}),
                None,
                Some(json!(1.5)),
            ),
            ("string-pid", json!({"parent_pid": "701"}), None, None),
            ("no-pid", json!({"cwd": "/fixture"}), None, None),
            (
                "string-time",
                json!({"parent_pid": 701, "parent_create_time": "1234.5"}),
                Some(701),
                Some(json!("1234.5")),
            ),
        ];
        for (thread, context, owner_pid, owner_create_time) in cases {
            let id = insert(pool, Row::terminal(thread, "active", context)).await?;
            assert_eq!(
                store.live_terminal(key(thread)).await?,
                Some(TerminalOwner {
                    session_id: id.to_string(),
                    owner_pid,
                    owner_create_time,
                }),
                "{thread}"
            );
        }
        Ok(())
    })
}

#[test]
fn startup_pin_reads_only_a_pinned_mark_on_the_machine() -> anyhow::Result<()> {
    with_pool(async |pool| {
        mark(pool, MACHINE, "pinned", Some(CLI)).await?;
        mark(pool, MACHINE, "unpinned", None).await?;
        mark(pool, FOREIGN, "foreign-only", Some(OTHER_CLI)).await?;
        let store = HookCliClaimStore::new(pool);
        assert_eq!(store.startup_pin(key("pinned")).await?, Some(CLI));
        assert_eq!(store.startup_pin(key("unpinned")).await?, None);
        assert_eq!(store.startup_pin(key("foreign-only")).await?, None);
        assert_eq!(store.startup_pin(key("unmarked")).await?, None);
        Ok(())
    })
}

#[test]
fn own_expired_terminal_finds_the_newest_expired_row_this_cli_still_owns() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);

        // Its newest row expired while storing this CLI, within clock resolution, and a
        // deleted row is never the newest.
        let near = json!({"parent_pid": CLI.cli_pid, "parent_create_time": 1234.9});
        let own = insert(pool, Row::terminal("own", "expired", near).aged(10)).await?;
        insert(
            pool,
            Row::terminal("own", "expired", owner(OTHER_CLI))
                .aged(20)
                .in_project(PROJECTS[0]),
        )
        .await?;
        insert(
            pool,
            Row::terminal("own", "deleted", owner(OTHER_CLI))
                .aged(1)
                .in_project(PROJECTS[1]),
        )
        .await?;
        assert_eq!(
            store.own_expired_terminal(key("own"), CLI).await?,
            Some(own.to_string())
        );

        // The newest row is live: nothing to bring back.
        insert(
            pool,
            Row::terminal("newest-live", "expired", owner(CLI)).aged(20),
        )
        .await?;
        insert(
            pool,
            Row::terminal("newest-live", "idle", owner(OTHER_CLI))
                .aged(10)
                .in_project(PROJECTS[0]),
        )
        .await?;
        assert_eq!(
            store.own_expired_terminal(key("newest-live"), CLI).await?,
            None
        );

        // The newest row stores another CLI.
        insert(
            pool,
            Row::terminal("other-owner", "expired", owner(OTHER_CLI)),
        )
        .await?;
        assert_eq!(
            store.own_expired_terminal(key("other-owner"), CLI).await?,
            None
        );

        // A stored start time that is not a number names no process.
        let text = json!({"parent_pid": CLI.cli_pid, "parent_create_time": "1234.5"});
        insert(pool, Row::terminal("text-time", "expired", text)).await?;
        assert_eq!(
            store.own_expired_terminal(key("text-time"), CLI).await?,
            None
        );
        Ok(())
    })
}

#[test]
fn own_expired_terminal_refuses_a_cli_that_moved_to_another_live_row() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        insert(pool, Row::terminal("left", "expired", owner(CLI))).await?;
        // A live row on another machine is not this CLI's seat here.
        let elsewhere = Row {
            machine: FOREIGN,
            ..Row::terminal("elsewhere", "active", owner(CLI))
        };
        insert(pool, elsewhere).await?;
        assert!(
            store
                .own_expired_terminal(key("left"), CLI)
                .await?
                .is_some()
        );

        insert(pool, Row::terminal("moved-to", "waiting", owner(CLI))).await?;
        assert_eq!(store.own_expired_terminal(key("left"), CLI).await?, None);
        Ok(())
    })
}

#[test]
fn take_over_swaps_the_owner_only_while_the_row_stores_the_owner_read() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        let context = json!({
            "parent_pid": OTHER_CLI.cli_pid,
            "parent_create_time": OTHER_CLI.cli_create_time,
            "parent_name": "codex",
            "cwd": "/fixture",
        });
        let id = insert(pool, Row::terminal("taken", "active", context)).await?;
        let read = store.live_terminal(key("taken")).await?.expect("live row");

        assert!(store.take_over(key("taken"), &read, CLI).await?);
        assert_eq!(
            terminal_context(pool, id).await?,
            json!({"parent_pid": 701, "parent_create_time": 1234.5, "cwd": "/fixture"})
        );

        // The row no longer stores the owner read, so a racing swap loses.
        let racer = StartupPin {
            cli_pid: 703,
            cli_create_time: 3456.5,
        };
        assert!(!store.take_over(key("taken"), &read, racer).await?);
        assert_eq!(terminal_context(pool, id).await?["parent_pid"], 701);
        Ok(())
    })
}

#[test]
fn take_over_loses_once_the_row_read_is_no_longer_the_live_terminal_row() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        let changes = [
            (
                "expired",
                "UPDATE sessions SET status = 'expired' WHERE id = $1",
            ),
            (
                "rethreaded",
                "UPDATE sessions SET external_id = 'another-thread' WHERE id = $1",
            ),
            (
                "moved",
                "UPDATE sessions SET machine_id = '7c310000-0000-4000-8000-000000000004'
                 WHERE id = $1",
            ),
            (
                "retyped",
                "UPDATE sessions SET session_type = 'web_chat' WHERE id = $1",
            ),
        ];
        for (thread, change) in changes {
            let id = insert(pool, Row::terminal(thread, "active", owner(OTHER_CLI))).await?;
            let read = store.live_terminal(key(thread)).await?.expect("live row");
            // The row changes between the read and the swap.
            pool.get().await?.execute(change, &[&id]).await?;
            assert!(!store.take_over(key(thread), &read, CLI).await?, "{thread}");
            assert_eq!(
                terminal_context(pool, id).await?,
                owner(OTHER_CLI),
                "{thread}"
            );
        }
        Ok(())
    })
}

#[test]
fn take_over_matches_an_owner_stored_with_no_start_time() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        let context = json!({"parent_pid": OTHER_CLI.cli_pid});
        let id = insert(pool, Row::terminal("timeless", "active", context)).await?;
        let read = store
            .live_terminal(key("timeless"))
            .await?
            .expect("live row");
        assert!(store.take_over(key("timeless"), &read, CLI).await?);
        assert_eq!(
            terminal_context(pool, id).await?,
            json!({"parent_pid": 701, "parent_create_time": 1234.5})
        );
        Ok(())
    })
}

#[test]
fn a_first_pin_takes_only_an_unpinned_mark_and_never_creates_one() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        mark(pool, MACHINE, "fresh", None).await?;
        mark(pool, FOREIGN, "fresh", None).await?;
        let created = stored_mark(pool, MACHINE, "fresh").await?.expect("mark").2;

        assert!(store.pin_startup(key("fresh"), CLI, None).await?);
        assert_eq!(
            stored_mark(pool, MACHINE, "fresh").await?,
            Some((Some(701), Some(1234.5), created.clone()))
        );
        // The first pin stands, and re-pinning it still reads back as held.
        assert!(!store.pin_startup(key("fresh"), OTHER_CLI, None).await?);
        assert!(store.pin_startup(key("fresh"), CLI, None).await?);
        assert_eq!(
            stored_mark(pool, MACHINE, "fresh").await?,
            Some((Some(701), Some(1234.5), created))
        );
        assert_eq!(
            stored_mark(pool, FOREIGN, "fresh")
                .await?
                .map(|mark| (mark.0, mark.1)),
            Some((None, None))
        );

        assert!(!store.pin_startup(key("unmarked"), CLI, None).await?);
        assert_eq!(stored_mark(pool, MACHINE, "unmarked").await?, None);
        Ok(())
    })
}

#[test]
fn a_displacing_pin_replaces_only_the_exact_dead_pin_and_refreshes_its_age() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let store = HookCliClaimStore::new(pool);
        mark(pool, MACHINE, "held", Some(OTHER_CLI)).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE session_startup_marks
                 SET created_at = clock_timestamp() - interval '6 days'
                 WHERE machine_id = $1 AND external_id = 'held'",
                &[&MACHINE],
            )
            .await?;
        let aged = stored_mark(pool, MACHINE, "held").await?.expect("mark").2;

        // The right pid with another start time is not the pin the caller proved dead.
        let wrong_time = StartupPin {
            cli_pid: OTHER_CLI.cli_pid,
            cli_create_time: 9999.5,
        };
        assert!(
            !store
                .pin_startup(key("held"), CLI, Some(wrong_time))
                .await?
        );
        assert_eq!(
            stored_mark(pool, MACHINE, "held").await?,
            Some((Some(702), Some(2345.5), aged.clone()))
        );

        assert!(store.pin_startup(key("held"), CLI, Some(OTHER_CLI)).await?);
        let (pid, time, created) = stored_mark(pool, MACHINE, "held").await?.expect("mark");
        assert_eq!((pid, time), (Some(701), Some(1234.5)));
        assert!(created > aged, "{created} refreshes {aged}");

        assert!(
            !store
                .pin_startup(key("no-mark"), CLI, Some(OTHER_CLI))
                .await?
        );
        assert_eq!(stored_mark(pool, MACHINE, "no-mark").await?, None);
        Ok(())
    })
}
