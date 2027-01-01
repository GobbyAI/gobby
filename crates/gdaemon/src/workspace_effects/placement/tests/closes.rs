//! The three closes as both surfaces serve them: replies, refusals, published events and the
//! terminals they kill follow `src/gobby/terminals/workspace_ops.py`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, Weak};

use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects,
};

use super::super::coexistence::IN_DOUBT;
use super::*;

const CALLER: Uuid = Uuid::from_u128(301);
const RELATIVE: Uuid = Uuid::from_u128(302);
const RUN: Uuid = Uuid::from_u128(303);
const LEFT_TERMINAL: Uuid = Uuid::from_u128(201);
const RIGHT_TERMINAL: Uuid = Uuid::from_u128(202);
const SIDE_TERMINAL: Uuid = Uuid::from_u128(203);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(204);

#[derive(Debug, PartialEq)]
struct Kill {
    terminal: Uuid,
    /// Whether a pane row still named the terminal when its kill was asked for.
    bound: bool,
    /// The last published sequence number at that time.
    sequence: Option<u64>,
}

/// A host that records each kill, runs `during` once inside the first one, and then answers.
struct KillHost {
    pool: Pool,
    lease: OnceLock<Weak<TerminalLease>>,
    kills: Mutex<Vec<Kill>>,
    during: Mutex<Option<String>>,
    fails: bool,
    /// A failure answers `false`, not an error.
    unconfirmed: AtomicBool,
}

impl TerminalEffects for KillHost {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        NoHost.terminal(id)
    }
    fn machine_owner(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        NoHost.machine_owner(id)
    }
    fn locate<'a>(&'a self, row: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        NoHost.locate(row)
    }
    fn open<'a>(
        &'a self,
        locator: &'a Locator,
        encoding: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        NoHost.open(locator, encoding)
    }
    fn history<'a>(
        &'a self,
        row: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        NoHost.history(row)
    }
    fn create(&self, request: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        NoHost.create(request)
    }
    fn kill<'a>(&'a self, row: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|error| error.to_string())?;
            let bound = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM workspace_panes WHERE terminal_id = $1)",
                    &[&row.id],
                )
                .await
                .map_err(|error| error.to_string())?
                .get(0);
            self.kills.lock().unwrap().push(Kill {
                terminal: row.id,
                bound,
                sequence: self
                    .lease
                    .get()
                    .and_then(Weak::upgrade)
                    .and_then(|lease| lease.inventory_snapshot()["seq"].as_u64()),
            });
            let during = self.during.lock().unwrap().take();
            if let Some(sql) = during {
                client
                    .batch_execute(&sql)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            if self.fails && self.unconfirmed.load(Ordering::Relaxed) {
                return Ok(false);
            }
            if self.fails {
                return Err("fixture host refused".into());
            }
            Ok(true)
        })
    }
}

/// The desk with a recording host, one caller session in PROJECT and a second one, without a
/// parent, in OTHER_PROJECT.
async fn desk(fails: bool, during: Option<String>) -> Result<(Desk, Arc<KillHost>)> {
    let fixture = Fixture::new().await?;
    let host = Arc::new(KillHost {
        pool: Fixture::connect(&fixture.db)?,
        lease: OnceLock::new(),
        kills: Mutex::default(),
        during: Mutex::new(during),
        fails,
        unconfirmed: AtomicBool::default(),
    });
    let desk = Desk::with_host(fixture, host.clone(), |_| BroadcastBroker::default()).await?;
    host.lease
        .set(Arc::downgrade(&desk.lease))
        .ok()
        .context("one lease")?;
    sql(
        &desk,
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ('{CALLER}', 'caller', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                        ('{RELATIVE}', 'relative', '{MACHINE}', 'codex', '{OTHER_PROJECT}',
                         'active');"
        ),
    )
    .await?;
    Ok((desk, host))
}

async fn sql(desk: &Desk, statements: &str) -> Result<()> {
    Ok(desk
        .fixture
        .pool
        .get()
        .await?
        .batch_execute(statements)
        .await?)
}

async fn foreign(desk: &Desk, terminal: Uuid) -> Result<()> {
    sql(
        desk,
        &format!("UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{terminal}';"),
    )
    .await
}

async fn adopted(desk: &Desk, pane: Uuid) -> Result<()> {
    sql(
        desk,
        &format!("UPDATE workspace_panes SET owns_terminal = false WHERE id = '{pane}';"),
    )
    .await
}

async fn state(desk: &Desk, terminal: Uuid) -> Result<String> {
    Ok(desk
        .fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT state::text FROM terminals WHERE id = $1",
            &[&terminal],
        )
        .await?
        .get(0))
}

/// Call `name` as the session `CALLER`.
async fn as_caller(desk: &Desk, name: &str, arguments: Value) -> Result<Value> {
    let context = ToolContext {
        caller: Some(ToolCaller::Session {
            session_id: CALLER.to_string(),
            user_id: Some(USER.to_string()),
            project_id: PROJECT.to_string(),
        }),
        session_id: Some(CALLER.to_string()),
        ..ToolContext::default()
    };
    Ok(desk
        .tools
        .call("gobby-workspaces", name, context, arguments)
        .await?)
}

fn outside(terminal: Uuid) -> Value {
    refusal(
        "forbidden",
        format!("Terminal {terminal} is outside the actor's project and agent tree"),
    )
}

fn killed(host: &KillHost) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = host
        .kills
        .lock()
        .unwrap()
        .iter()
        .map(|kill| kill.terminal)
        .collect();
    ids.sort();
    ids
}

/// Every kill came after the rows were gone and after the close was announced.
fn assert_killed_last(host: &KillHost, desk: &Desk, before: Option<u64>) {
    let now = desk.sequence();
    assert!(now > before);
    for kill in host.kills.lock().unwrap().iter() {
        assert!(!kill.bound, "{kill:?}");
        assert_eq!(kill.sequence, now, "{kill:?}");
    }
}

#[tokio::test]
async fn closing_a_tab_kills_its_owned_and_adopted_terminals_after_the_event() -> Result<()> {
    let (mut desk, host) = desk(false, None).await?;
    adopted(&desk, RIGHT).await?;
    let before = desk.sequence();
    let closed = desk.done("close_tab", json!({"tab": TAB})).await?;
    assert_eq!(ids(&closed["removed_tabs"]), [TAB.to_string()]);
    assert_eq!(
        ids(&closed["removed_panes"]),
        [LEFT.to_string(), RIGHT.to_string()]
    );
    assert_eq!(killed(&host), [LEFT_TERMINAL, RIGHT_TERMINAL]);
    assert_killed_last(&host, &desk, before);
    assert_eq!(
        desk.heard().await?,
        [event(
            "tab.closed",
            WORKSPACE,
            Some(PROJECT),
            json!({"tabs": closed["removed_tabs"], "panes": closed["removed_panes"]})
        )]
    );
    Ok(())
}

#[tokio::test]
async fn closing_a_workspace_kills_every_terminal_of_every_project_for_the_operator() -> Result<()>
{
    let (mut desk, host) = desk(false, None).await?;
    foreign(&desk, OTHER_TERMINAL).await?;
    adopted(&desk, SIDE).await?;
    let before = desk.sequence();
    let closed = desk
        .socket("workspace.close", json!({"workspace": WORKSPACE}))
        .await?;
    assert_eq!(closed["id"], json!(WORKSPACE));
    assert_eq!(
        killed(&host),
        [LEFT_TERMINAL, RIGHT_TERMINAL, SIDE_TERMINAL, OTHER_TERMINAL]
    );
    assert_killed_last(&host, &desk, before);
    assert_eq!(
        desk.heard().await?,
        [event(
            "workspace.closed",
            WORKSPACE,
            None,
            json!({"workspace": closed})
        )]
    );
    Ok(())
}

#[tokio::test]
async fn closing_the_last_pane_of_a_tab_removes_the_tab_and_kills_an_adopted_terminal() -> Result<()>
{
    let (mut desk, host) = desk(false, None).await?;
    adopted(&desk, SIDE).await?;
    let before = desk.sequence();
    let closed = desk.done("close_pane", json!({"pane": SIDE})).await?;
    assert_eq!(ids(&closed["removed_panes"]), [SIDE.to_string()]);
    assert_eq!(ids(&closed["removed_tabs"]), [SIDE_TAB.to_string()]);
    assert_eq!(killed(&host), [SIDE_TERMINAL]);
    assert_killed_last(&host, &desk, before);
    let kinds: Vec<Value> = desk
        .heard()
        .await?
        .iter()
        .map(|event| event["kind"].clone())
        .collect();
    assert_eq!(kinds, ["pane.removed", "tab.removed"]);
    Ok(())
}

#[tokio::test]
async fn one_terminal_outside_the_callers_scope_stops_the_whole_close() -> Result<()> {
    let (mut desk, host) = desk(false, None).await?;
    foreign(&desk, RIGHT_TERMINAL).await?;
    for owned in [true, false] {
        if !owned {
            adopted(&desk, RIGHT).await?;
        }
        let before = rows(&desk).await?;
        for (tool, arguments) in [
            ("close_pane", json!({"pane": RIGHT})),
            ("close_tab", json!({"tab": TAB})),
            ("close_workspace", json!({"workspace": WORKSPACE})),
        ] {
            assert_eq!(
                as_caller(&desk, tool, arguments).await?,
                outside(RIGHT_TERMINAL),
                "{tool}, owned: {owned}"
            );
        }
        assert_eq!(rows(&desk).await?, before);
    }
    assert!(killed(&host).is_empty());
    assert!(desk.heard().await?.is_empty());

    let closed = as_caller(&desk, "close_pane", json!({"pane": LEFT})).await?;
    assert_eq!(closed["success"], true, "{closed}");
    assert_eq!(killed(&host), [LEFT_TERMINAL]);
    Ok(())
}

#[tokio::test]
async fn a_foreign_terminal_of_the_callers_agent_tree_is_admitted() -> Result<()> {
    for (child, parent) in [(RELATIVE, CALLER), (CALLER, RELATIVE)] {
        let (desk, host) = desk(false, None).await?;
        foreign(&desk, SIDE_TERMINAL).await?;
        sql(
            &desk,
            &format!(
                "UPDATE terminals SET session_id = '{RELATIVE}' WHERE id = '{SIDE_TERMINAL}';"
            ),
        )
        .await?;
        assert_eq!(
            as_caller(&desk, "close_tab", json!({"tab": SIDE_TAB})).await?,
            outside(SIDE_TERMINAL)
        );
        sql(
            &desk,
            &format!("UPDATE sessions SET parent_session_id = '{parent}' WHERE id = '{child}';"),
        )
        .await?;
        let closed = as_caller(&desk, "close_tab", json!({"tab": SIDE_TAB})).await?;
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(killed(&host), [SIDE_TERMINAL]);
    }
    Ok(())
}

#[tokio::test]
async fn an_autonomous_caller_is_refused_only_when_a_terminal_would_be_killed() -> Result<()> {
    let (desk, host) = desk(false, None).await?;
    sql(
        &desk,
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
                 VALUES ('{RUN}', '{MACHINE}', '{RELATIVE}', 'claude', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CALLER}';"
        ),
    )
    .await?;
    let before = rows(&desk).await?;
    assert_eq!(
        as_caller(&desk, "close_tab", json!({"tab": TAB})).await?,
        refusal(
            "forbidden",
            "Autonomous agent sessions cannot act on terminals"
        )
    );
    assert_eq!(rows(&desk).await?, before);
    let empty = as_caller(&desk, "close_workspace", json!({"workspace": SECOND})).await?;
    assert_eq!(empty["workspace"]["id"], json!(SECOND), "{empty}");
    assert!(killed(&host).is_empty());
    Ok(())
}

#[tokio::test]
async fn an_exited_terminal_is_neither_checked_nor_killed() -> Result<()> {
    let (mut desk, host) = desk(false, None).await?;
    foreign(&desk, RIGHT_TERMINAL).await?;
    sql(
        &desk,
        &format!("UPDATE terminals SET state = 'exited' WHERE id = '{RIGHT_TERMINAL}';"),
    )
    .await?;
    // The entry sweep removes the named pane, and that is then the whole operation.
    let swept = as_caller(&desk, "close_pane", json!({"pane": RIGHT})).await?;
    assert_eq!(ids(&swept["removed_panes"]), [RIGHT.to_string()], "{swept}");
    let heard = desk.heard().await?;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(heard[0]["kind"], "pane.removed");
    assert!(killed(&host).is_empty());
    assert_eq!(state(&desk, RIGHT_TERMINAL).await?, "exited");
    Ok(())
}

#[tokio::test]
async fn a_spawn_in_flight_is_busy_and_access_is_refused_first() -> Result<()> {
    let (desk, host) = desk(false, None).await?;
    let layout = json!({"kind": "split", "axis": "horizontal", "ratio": 0.5,
        "children": [leaf(LEFT), {"kind": "split", "axis": "vertical", "ratio": 0.5,
            "children": [leaf(RIGHT), leaf(PYTHON_PANE)]}]});
    sql(
        &desk,
        &format!(
            "INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal)
                 VALUES ('{PYTHON_PANE}', '{TAB}', 4, true);
             UPDATE workspace_tabs SET layout = '{layout}' WHERE id = '{TAB}';"
        ),
    )
    .await?;
    let before = rows(&desk).await?;
    let busy = refusal(
        "busy",
        format!("Pane {PYTHON_PANE} has a spawn in flight; retry"),
    );
    for (tool, arguments) in [
        ("close_pane", json!({"pane": PYTHON_PANE})),
        ("close_tab", json!({"tab": TAB})),
        ("close_workspace", json!({"workspace": WORKSPACE})),
    ] {
        assert_eq!(as_caller(&desk, tool, arguments).await?, busy, "{tool}");
    }
    foreign(&desk, LEFT_TERMINAL).await?;
    assert_eq!(
        as_caller(&desk, "close_tab", json!({"tab": TAB})).await?,
        outside(LEFT_TERMINAL)
    );
    assert_eq!(rows(&desk).await?, before);
    assert!(killed(&host).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_failed_kill_leaves_the_close_done_and_the_live_row_orphaned() -> Result<()> {
    for unconfirmed in [false, true] {
        let (desk, host) = desk(true, None).await?;
        host.unconfirmed.store(unconfirmed, Ordering::Relaxed);
        desk.done("close_tab", json!({"tab": TAB})).await?;
        assert_eq!(killed(&host), [LEFT_TERMINAL, RIGHT_TERMINAL]);
        for terminal in [LEFT_TERMINAL, RIGHT_TERMINAL] {
            assert_eq!(state(&desk, terminal).await?, "orphaned", "{unconfirmed}");
        }
        assert_eq!(state(&desk, SIDE_TERMINAL).await?, "live");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_kill_leaves_a_pending_row_to_its_spawn_owner() -> Result<()> {
    let (desk, host) = desk(true, None).await?;
    sql(
        &desk,
        &format!(
            "UPDATE terminals SET state = 'pending', locator = NULL, locator_key = NULL,
                 host_epoch = NULL WHERE id = '{SIDE_TERMINAL}';"
        ),
    )
    .await?;
    desk.done("close_tab", json!({"tab": SIDE_TAB})).await?;
    assert_eq!(killed(&host), [SIDE_TERMINAL]);
    assert_eq!(state(&desk, SIDE_TERMINAL).await?, "pending");
    Ok(())
}

#[tokio::test]
async fn a_failed_kill_does_not_orphan_a_row_that_changed_since() -> Result<()> {
    for change in [
        "attempt_generation = attempt_generation + 1".to_owned(),
        // The same attempt under another session, project, owner or host binding.
        format!("session_id = '{RELATIVE}'"),
        format!("project_id = '{OTHER_PROJECT}'"),
        "ownership = 'external', spawn_key = NULL".to_owned(),
        "host_epoch = 'another-host-epoch'".to_owned(),
    ] {
        let during = format!("UPDATE terminals SET {change} WHERE id = '{SIDE_TERMINAL}';");
        let (desk, host) = desk(true, Some(during)).await?;
        desk.done("close_tab", json!({"tab": SIDE_TAB})).await?;
        assert_eq!(killed(&host), [SIDE_TERMINAL]);
        assert_eq!(state(&desk, SIDE_TERMINAL).await?, "live", "{change}");
    }
    Ok(())
}

#[tokio::test]
async fn a_terminal_held_in_doubt_is_orphaned_without_a_kill() -> Result<()> {
    let (desk, host) = desk(false, None).await?;
    desk.fixture
        .pool
        .transaction(None, async |tx| {
            repository::insert(tx, &live(IN_DOUBT.as_u128())).await?;
            tx.execute(
                "UPDATE workspace_panes SET terminal_id = $1 WHERE id = $2",
                &[&IN_DOUBT, &RIGHT],
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    // The fixture reports the doubt only when asked for this terminal alone, so it first shows at
    // the kill. An earlier doubt makes the close busy.
    desk.done("close_tab", json!({"tab": TAB})).await?;
    assert_eq!(killed(&host), [LEFT_TERMINAL]);
    assert_eq!(state(&desk, IN_DOUBT).await?, "orphaned");
    Ok(())
}

/// Python kills what it checked, whoever adopted it since (coordinator word 961d652a).
#[tokio::test]
async fn a_terminal_adopted_again_before_its_kill_is_still_killed() -> Result<()> {
    // Runs inside the first kill: both closed terminals get a new pane in the side tab.
    let again = format!(
        "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
             VALUES ('{LEFT}', '{SIDE_TAB}', 8, '{LEFT_TERMINAL}', false),
                    ('{RIGHT}', '{SIDE_TAB}', 9, '{RIGHT_TERMINAL}', false);"
    );
    let (desk, host) = desk(false, Some(again)).await?;
    desk.done("close_tab", json!({"tab": TAB})).await?;
    assert_eq!(killed(&host), [LEFT_TERMINAL, RIGHT_TERMINAL]);
    let bound: Vec<bool> = host
        .kills
        .lock()
        .unwrap()
        .iter()
        .map(|kill| kill.bound)
        .collect();
    assert_eq!(bound, [false, true]);
    Ok(())
}

#[tokio::test]
async fn a_pane_that_joined_after_the_check_stops_the_close() -> Result<()> {
    let (desk, host) = desk(false, None).await?;
    for (name, field, id) in [
        ("tab.close", "tab", SIDE_TAB),
        ("workspace.close", "workspace", WORKSPACE),
    ] {
        let joined = Uuid::new_v4();
        let arguments = serde_json::Map::from_iter([(field.to_owned(), json!(id))]);
        let request = WorkspaceOperation { name, arguments };
        let sweeper = &desk.service.sweeper;
        let Ok(closing) = sweeper.closing(&desk.service.store, &request).await else {
            anyhow::bail!("{name} could not be checked");
        };
        sql(
            &desk,
            &format!(
                "INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal)
                 VALUES ('{joined}', '{SIDE_TAB}', 7, true);"
            ),
        )
        .await?;
        let Err(refused) = sweeper.close(closing).await else {
            anyhow::bail!("{name} deleted a pane it never checked");
        };
        assert_eq!(refused.code, "busy", "{name}");
        let client = desk.fixture.pool.get().await?;
        let checked = client
            .query(
                "SELECT 1 FROM workspace_panes WHERE id = ANY($1)",
                &[&vec![LEFT, RIGHT, SIDE]],
            )
            .await?;
        assert_eq!(checked.len(), 3, "{name}");
        let left = client
            .execute("DELETE FROM workspace_panes WHERE id = $1", &[&joined])
            .await?;
        assert_eq!(left, 1, "{name}");
    }
    assert!(killed(&host).is_empty());
    Ok(())
}
