//! The Sessions family's terminal ports over terminal rows: `get_live_for_session`, the
//! expiry route's tracked kill (unavailable until it shares bind's exclusion), and
//! `bind_session`
//! (`storage/terminals.py:405-529`, `servers/routes/sessions/lifecycle.py:368-398`).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::process_birth_identity;
use gobby_daemon::session_terminals::SessionTerminals;
use gobby_sessions::ports::TerminalBinding;
use gobby_sessions::terminal_kill::ExpiryTerminal;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::fixture_database::migrated_database;

const HOME: Uuid = Uuid::from_u128(0x37790000_0000_4000_8000_000000000001);
const AWAY: Uuid = Uuid::from_u128(0x37790000_0000_4000_8000_000000000002);
const USER: Uuid = Uuid::from_u128(0x37790000_0000_4000_8000_000000000003);
const MACHINE: Uuid = Uuid::from_u128(0x37790000_0000_4000_8000_000000000004);
const SESSION: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000001);
const QUIET: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000002);
const LIVE_HOLDER: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000003);
const DEAD_HOLDER: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000004);
const EXPIRED_HOLDER: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000005);
const HEADLESS: Uuid = Uuid::from_u128(0x37791000_0000_4000_8000_000000000006);
const PENDING: Uuid = Uuid::from_u128(0x37792000_0000_4000_8000_000000000001);
const LIVE: Uuid = Uuid::from_u128(0x37792000_0000_4000_8000_000000000002);
const EXITED: Uuid = Uuid::from_u128(0x37792000_0000_4000_8000_000000000003);
const UNBOUND: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000001);
const SETTLED: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000002);
const KEPT: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000003);
const FOREIGN: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000004);
const FINISHED: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000005);
const HELD_LIVE: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000006);
const HELD_DEAD: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000007);
const HELD_EXPIRED: Uuid = Uuid::from_u128(0x37793000_0000_4000_8000_000000000008);

/// A migrated database on the isolated hub, with one user, machine and two projects.
fn database() -> anyhow::Result<(RunDatabase, postgres::Client)> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{USER}', 'session-terminals@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{MACHINE}', 'session-terminals', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{HOME}', 'terminals-home'), ('{AWAY}', 'terminals-away');"
    ))?;
    Ok((database, client))
}

fn pool(database: &RunDatabase) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-session-terminals".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// One `sessions` row of `HOME` on `MACHINE`.
fn session_sql(id: Uuid, seq: i32, session_type: &str, status: &str, context: &Value) -> String {
    format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
             session_type, status, terminal_context)
         VALUES ('{id}', 'external-{seq}', '{MACHINE}', 'claude', '{HOME}', {seq},
             '{session_type}', '{status}', '{context}'::jsonb);"
    )
}

/// One gobby-owned native row with no identity (pending or settled), or a live one with a
/// locator and a host epoch.
fn terminal_sql(
    id: Uuid,
    project: Uuid,
    state: &str,
    session: Option<Uuid>,
    updated_at: &str,
) -> String {
    let session = session.map_or("NULL".to_owned(), |id| format!("'{id}'"));
    let (locator, key, epoch) = if state == "live" {
        (
            "'{\"pane\": \"synthetic\"}'::jsonb".to_owned(),
            format!("'locator-{id}'"),
            "'epoch-synthetic'".to_owned(),
        )
    } else {
        ("NULL".to_owned(), "NULL".to_owned(), "NULL".to_owned())
    };
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
             project_id, session_id, locator, locator_key, host_epoch, updated_at)
         VALUES ('{id}', 'native', 'gobby', '{state}', 'spawn-{id}', '{MACHINE}', '{project}',
             {session}, {locator}, {key}, {epoch}, '{updated_at}');"
    )
}

/// A terminal, its bound session and its last bound session.
type Binding = (Uuid, Option<Uuid>, Option<Uuid>);

/// Each terminal's bound session and last bound session.
fn bindings(client: &mut postgres::Client, ids: &[Uuid]) -> anyhow::Result<Vec<Binding>> {
    let mut found = Vec::new();
    for id in ids {
        let row = client.query_one(
            "SELECT session_id::text, last_bound_session_id::text FROM terminals WHERE id = $1::text::uuid",
            &[&id.to_string()],
        )?;
        let read = |index: usize| -> anyhow::Result<Option<Uuid>> {
            Ok(row
                .get::<_, Option<String>>(index)
                .map(|text| text.parse())
                .transpose()?)
        };
        found.push((*id, read(0)?, read(1)?));
    }
    Ok(found)
}

/// Expiry finds the newest pending or live row bound to the session; a settled row,
/// however recent, is not tracked.
#[test]
fn session_terminals_find_the_newest_live_terminal() -> anyhow::Result<()> {
    let (database, mut client) = database()?;
    client.batch_execute(&format!(
        "{}{}{}{}{}",
        session_sql(SESSION, 1, "terminal", "active", &json!({})),
        session_sql(QUIET, 2, "terminal", "active", &json!({})),
        terminal_sql(
            PENDING,
            HOME,
            "pending",
            Some(SESSION),
            "2026-01-01 00:00:00+00"
        ),
        terminal_sql(LIVE, HOME, "live", Some(SESSION), "2026-01-02 00:00:00+00"),
        terminal_sql(
            EXITED,
            HOME,
            "exited",
            Some(SESSION),
            "2026-01-03 00:00:00+00"
        ),
    ))?;
    let pool = pool(&database)?;
    let terminals = SessionTerminals::new(Arc::clone(&pool));
    let runtime = runtime()?;
    let found = runtime
        .block_on(terminals.find_tracked(SESSION))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        found,
        Some(LIVE),
        "newest pending or live row by updated_at"
    );
    let quiet = runtime
        .block_on(terminals.find_tracked(QUIET))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(quiet, None, "a session with no row tracks nothing");

    drop(terminals);
    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}

/// A tracked terminal is never terminated from these ports yet: bind and expiry do not
/// share an exclusion boundary across the kill, so expiry is told the runtime is
/// unavailable. The ports hold no worker handle, so no worker request can follow. An
/// untracked process whose recorded identity no longer matches is never signalled.
#[test]
fn session_terminals_leave_tracked_terminals_unavailable() -> anyhow::Result<()> {
    let (database, client) = database()?;
    let pool = pool(&database)?;
    let runtime = runtime()?;
    runtime.block_on(async {
        let terminals = SessionTerminals::new(Arc::clone(&pool));
        let error = terminals
            .terminate_tracked(SESSION, LIVE)
            .await
            .expect_err("tracked termination is unavailable");
        assert_eq!(error.class(), DomainErrorClass::Unavailable);

        let identity =
            process_birth_identity(std::process::id()).expect("this test process is visible");
        let mut changed = Map::new();
        changed.insert("parent_pid".into(), json!(std::process::id()));
        changed.insert(
            "parent_create_time".into(),
            json!(identity.created_at - 100.0),
        );
        changed.insert("parent_name".into(), json!(identity.name));
        assert!(
            !terminals.verify_and_terminate_untracked(&changed).await,
            "a reused pid is never signalled"
        );
        assert!(
            !terminals.verify_and_terminate_untracked(&Map::new()).await,
            "no recorded process, nothing to signal"
        );
        drop(terminals);
        anyhow::Ok(())
    })?;

    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}

/// A terminal session binds the pane it started in and lets go of its other settled
/// gobby rows. A pane held by another session's still running CLI, a row of another
/// project, a settled row, a non-terminal session and a malformed id all refuse and
/// change nothing. A holder whose CLI is gone, or whose session no longer owns a
/// terminal, gives the pane up.
#[test]
fn session_terminals_bind_a_terminal_session() -> anyhow::Result<()> {
    let (database, mut client) = database()?;
    let identity =
        process_birth_identity(std::process::id()).expect("this test process is visible");
    let running = json!({
        "parent_pid": std::process::id(),
        "parent_create_time": identity.created_at,
        "parent_name": identity.name,
    });
    let gone = json!({
        "parent_pid": std::process::id(),
        "parent_create_time": identity.created_at - 100.0,
        "parent_name": identity.name,
    });
    let at = "2026-01-01 00:00:00+00";
    client.batch_execute(&format!(
        "{}{}{}{}{}{}{}{}{}{}{}{}{}",
        session_sql(SESSION, 1, "terminal", "active", &json!({})),
        session_sql(LIVE_HOLDER, 2, "terminal", "active", &running),
        session_sql(DEAD_HOLDER, 3, "terminal", "active", &gone),
        session_sql(EXPIRED_HOLDER, 4, "terminal", "expired", &running),
        session_sql(HEADLESS, 5, "headless", "active", &json!({})),
        terminal_sql(UNBOUND, HOME, "pending", None, at),
        terminal_sql(SETTLED, HOME, "exited", Some(SESSION), at),
        terminal_sql(KEPT, HOME, "pending", Some(SESSION), at),
        terminal_sql(FOREIGN, AWAY, "pending", None, at),
        terminal_sql(FINISHED, HOME, "exited", None, at),
        terminal_sql(HELD_LIVE, HOME, "pending", Some(LIVE_HOLDER), at),
        terminal_sql(HELD_DEAD, HOME, "pending", Some(DEAD_HOLDER), at),
        terminal_sql(HELD_EXPIRED, HOME, "pending", Some(EXPIRED_HOLDER), at),
    ))?;
    let pool = pool(&database)?;
    let terminals = SessionTerminals::new(Arc::clone(&pool));
    let runtime = runtime()?;
    let bind = |terminal: &str, session: Uuid| {
        runtime.block_on(terminals.bind_session(terminal, session, HOME));
    };

    let refused = [FOREIGN, FINISHED, HELD_LIVE];
    let before = bindings(&mut client, &refused)?;
    bind("not-a-terminal-id", SESSION);
    for terminal in refused {
        bind(&terminal.to_string(), SESSION);
    }
    bind(&UNBOUND.to_string(), HEADLESS);
    assert_eq!(
        bindings(&mut client, &refused)?,
        before,
        "refusals change nothing"
    );
    assert_eq!(
        bindings(&mut client, &[UNBOUND])?,
        vec![(UNBOUND, None, None)],
        "a headless session never binds"
    );

    bind(&UNBOUND.to_string(), SESSION);
    assert_eq!(
        bindings(&mut client, &[UNBOUND, SETTLED, KEPT])?,
        vec![
            (UNBOUND, Some(SESSION), Some(SESSION)),
            (SETTLED, None, None),
            (KEPT, Some(SESSION), None),
        ],
        "bound; the session's settled row is detached, its pending row kept"
    );

    bind(&HELD_DEAD.to_string(), SESSION);
    bind(&HELD_EXPIRED.to_string(), SESSION);
    assert_eq!(
        bindings(&mut client, &[HELD_DEAD, HELD_EXPIRED])?,
        vec![
            (HELD_DEAD, Some(SESSION), Some(SESSION)),
            (HELD_EXPIRED, Some(SESSION), Some(SESSION)),
        ],
        "a holder whose CLI is gone, or that owns no terminal, gives the pane up"
    );

    drop(terminals);
    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}

const PRIOR: Uuid = Uuid::from_u128(0x38691000_0000_4000_8000_000000000001);
const REBOUND: Uuid = Uuid::from_u128(0x38692000_0000_4000_8000_000000000001);
const FIRST_BIND: Uuid = Uuid::from_u128(0x38692000_0000_4000_8000_000000000002);
const SAME_BIND: Uuid = Uuid::from_u128(0x38692000_0000_4000_8000_000000000003);
const REFUSED_BIND: Uuid = Uuid::from_u128(0x38692000_0000_4000_8000_000000000004);
const BYSTANDER: Uuid = Uuid::from_u128(0x38692000_0000_4000_8000_000000000005);
const WORKSPACE: Uuid = Uuid::from_u128(0x38693000_0000_4000_8000_000000000001);
const TAB: Uuid = Uuid::from_u128(0x38693000_0000_4000_8000_000000000002);

/// The pane over `terminal`, labelled with the terminal's name.
fn pane_sql(reference: u8, terminal: Uuid, label: &str) -> String {
    let pane = Uuid::from_u128(0x38694000_0000_4000_8000_000000000000 + u128::from(reference));
    format!(
        "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
         VALUES ('{pane}', '{TAB}', {reference}, '{terminal}', true, '{label}');"
    )
}

fn labels(client: &mut postgres::Client) -> anyhow::Result<Vec<(String, Option<String>)>> {
    Ok(client
        .query(
            "SELECT terminal_id::text, label FROM workspace_panes ORDER BY ref",
            &[],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// A bind that moves a terminal from the session it was last bound to clears that
/// terminal's pane label in the bind's transaction, as Python's `bind_session` does
/// (`storage/terminals.py:517-518`). A first bind, a rebind by the same session, a
/// refused bind and another terminal's pane keep their labels.
#[test]
fn session_terminals_rebind_clears_the_pane_label() -> anyhow::Result<()> {
    let (database, mut client) = database()?;
    let at = "2026-01-01 00:00:00+00";
    client.batch_execute(&format!(
        "{}{}{}{}{}{}{}
         UPDATE terminals SET last_bound_session_id = '{PRIOR}'
             WHERE id IN ('{REBOUND}', '{REFUSED_BIND}', '{BYSTANDER}');
         UPDATE terminals SET last_bound_session_id = '{SESSION}' WHERE id = '{SAME_BIND}';
         INSERT INTO workspaces (id, machine_id, ref, name)
             VALUES ('{WORKSPACE}', '{MACHINE}', 0, 'pane-labels');
         INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
             VALUES ('{TAB}', '{WORKSPACE}', 0, '{HOME}', 0, '{{}}'::jsonb);
         {}{}{}{}{}",
        session_sql(SESSION, 1, "terminal", "active", &json!({})),
        session_sql(PRIOR, 2, "terminal", "expired", &json!({})),
        terminal_sql(REBOUND, HOME, "live", None, at),
        terminal_sql(FIRST_BIND, HOME, "live", None, at),
        terminal_sql(SAME_BIND, HOME, "live", None, at),
        terminal_sql(REFUSED_BIND, AWAY, "live", None, at),
        terminal_sql(BYSTANDER, HOME, "live", None, at),
        pane_sql(0, REBOUND, "rebound"),
        pane_sql(1, FIRST_BIND, "first"),
        pane_sql(2, SAME_BIND, "same"),
        pane_sql(3, REFUSED_BIND, "refused"),
        pane_sql(4, BYSTANDER, "bystander"),
    ))?;
    let pool = pool(&database)?;
    let terminals = SessionTerminals::new(Arc::clone(&pool));
    let runtime = runtime()?;
    for terminal in [REBOUND, FIRST_BIND, SAME_BIND, REFUSED_BIND] {
        runtime.block_on(terminals.bind_session(&terminal.to_string(), SESSION, HOME));
    }

    assert_eq!(
        bindings(&mut client, &[REBOUND, FIRST_BIND, SAME_BIND, REFUSED_BIND])?,
        vec![
            (REBOUND, Some(SESSION), Some(SESSION)),
            (FIRST_BIND, Some(SESSION), Some(SESSION)),
            (SAME_BIND, Some(SESSION), Some(SESSION)),
            (REFUSED_BIND, None, Some(PRIOR)),
        ],
        "three binds land and the other project's row refuses"
    );
    assert_eq!(
        labels(&mut client)?,
        vec![
            (REBOUND.to_string(), None),
            (FIRST_BIND.to_string(), Some("first".to_owned())),
            (SAME_BIND.to_string(), Some("same".to_owned())),
            (REFUSED_BIND.to_string(), Some("refused".to_owned())),
            (BYSTANDER.to_string(), Some("bystander".to_owned())),
        ],
        "only the rebound terminal's pane label is cleared"
    );

    drop(terminals);
    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}
