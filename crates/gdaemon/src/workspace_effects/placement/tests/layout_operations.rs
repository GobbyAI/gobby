//! The workspace layout operations as both surfaces serve them: their replies, refusals and
//! published events follow `src/gobby/terminals/workspace_ops.py`.

use std::sync::Arc;

use futures_util::sink;
use gobby_core::admission::Caller;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_terminals::ws::{TerminalEffects, TerminalHandle, TerminalLease};
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceMcp, WorkspaceOpService, WorkspaceOperation, WorkspaceOps,
    WorkspaceRead, WorkspaceReadStore, WorkspaceSubscription,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::coexistence::{NoHost, PYTHON_PANE, PythonReservation};
use super::*;
use crate::websocket::broker::{BroadcastBroker, ConnectionId, Registration};
use crate::websocket::subscriptions::EntryMode;
use crate::workspace_effects::composition::WorkspaceRoutes;
use crate::workspace_effects::owners::CoexistingOwners;
use crate::workspace_effects::read_service::ReadService;

#[path = "closes.rs"]
mod closes;
#[cfg(unix)]
#[path = "pane_map.rs"]
mod pane_map;

const SECOND: Uuid = Uuid::from_u128(101);
const SIDE_TAB: Uuid = Uuid::from_u128(102);
const LEFT: Uuid = ATTEMPT.pane_id;
const RIGHT: Uuid = Uuid::from_u128(103);
const SIDE: Uuid = Uuid::from_u128(104);
const OTHER_PROJECT: Uuid = Uuid::from_u128(105);
const OTHER_TAB: Uuid = Uuid::from_u128(106);
const OTHER: Uuid = Uuid::from_u128(107);
const REMOTE: Uuid = Uuid::from_u128(108);
const REMOTE_WORKSPACE: Uuid = Uuid::from_u128(109);

type Service = ReadService<CoexistingOwners<PythonReservation>>;

/// Two workspaces on this machine: `WORKSPACE` with three tabs, `SECOND` empty.
struct Desk {
    fixture: Fixture,
    service: Arc<Service>,
    tools: ToolRegistry,
    read: Arc<WorkspaceRead>,
    lease: Arc<TerminalLease>,
    events: mpsc::UnboundedReceiver<Message>,
    _registration: Registration,
}

fn leaf(pane: Uuid) -> Value {
    json!({"kind": "pane", "pane_id": pane})
}

fn live(id: u128) -> Terminal {
    let slot = format!("slot-{id}");
    Terminal {
        id: Uuid::from_u128(id),
        state: State::Live,
        spawn_key: Some(slot.clone()),
        locator: Some(json!({"host_terminal_id": slot})),
        locator_key: Some(format!("native:fixture-host:{slot}")),
        host_epoch: Some("fixture-host".into()),
        ..pending()
    }
}

impl Desk {
    async fn new() -> Result<Self> {
        Self::with_broker(|_| BroadcastBroker::default()).await
    }

    async fn with_broker(broker: impl FnOnce(&Arc<Pool>) -> BroadcastBroker) -> Result<Self> {
        Self::with_host(Fixture::new().await?, Arc::new(NoHost), broker).await
    }

    async fn with_host(
        fixture: Fixture,
        host: Arc<dyn TerminalEffects>,
        broker: impl FnOnce(&Arc<Pool>) -> BroadcastBroker,
    ) -> Result<Self> {
        let split = json!({"kind": "split", "axis": "horizontal", "ratio": 0.5,
            "children": [leaf(LEFT), leaf(RIGHT)]});
        fixture
            .pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Elsewhere');
                     INSERT INTO machines (id, ref, hostname, owner_user_id)
                         VALUES ('{REMOTE}', 9, 'remote', '{USER}');
                     UPDATE machines SET ref = 1 WHERE id = '{MACHINE}';
                     INSERT INTO workspaces (id, machine_id, ref, name)
                         VALUES ('{SECOND}', '{MACHINE}', 2, 'Second'),
                                ('{REMOTE_WORKSPACE}', '{REMOTE}', 1, 'Remote');
                     UPDATE workspace_tabs SET layout = '{split}', title = 'Main'
                         WHERE id = '{TAB}';
                     INSERT INTO workspace_tabs
                         (id, workspace_id, ref, project_id, position, layout, title)
                         VALUES ('{SIDE_TAB}', '{WORKSPACE}', 2, '{PROJECT}', 1,
                                 '{}', 'Side'),
                                ('{OTHER_TAB}', '{WORKSPACE}', 3, '{OTHER_PROJECT}', 2,
                                 '{}', NULL);",
                leaf(SIDE),
                leaf(OTHER),
            ))
            .await?;
        fixture
            .pool
            .transaction(None, async |tx| {
                for (number, pane, tab, reference) in [
                    (201, LEFT, TAB, 1_i32),
                    (202, RIGHT, TAB, 2),
                    (203, SIDE, SIDE_TAB, 1),
                    (204, OTHER, OTHER_TAB, 1),
                ] {
                    let terminal = live(number);
                    repository::insert(tx, &terminal).await?;
                    tx.execute(
                        "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
                         VALUES ($1, $2, $3, $4, true)",
                        &[&pane, &tab, &reference, &terminal.id],
                    )
                    .await?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await?;

        let pool = Arc::new(Fixture::connect(&fixture.db)?);
        let native = Arc::new(ready_owner()?);
        let terminal = Arc::new(TerminalHandle::default());
        let lease = TerminalLease::new(host);
        terminal.bind(lease.clone());
        let broker = broker(&pool);
        let mut extensions = Extensions::new();
        let mut bound = None;
        WorkspaceRoutes {
            ws: RouteBackend::Native,
            mcp: RouteBackend::Native,
        }
        .install(
            &mut extensions,
            Arc::clone(&pool),
            CoexistingOwners {
                python: PythonReservation,
                native,
            },
            |sweeper, fence| {
                let service = Arc::new(ReadService {
                    store: WorkspaceReadStore::new(pool, MACHINE),
                    sweeper,
                    terminal,
                    broker: broker.clone(),
                    fence,
                });
                bound = Some(Arc::clone(&service));
                Some(service)
            },
        );
        let (frames, events) = mpsc::unbounded_channel::<Message>();
        let registration = broker
            .register(
                ConnectionId::new(1),
                EntryMode::Direct,
                false,
                sink::unfold(frames, |frames, frame| async move {
                    frames.send(frame).map_err(|_| ())?;
                    Ok::<_, ()>(frames)
                }),
                || {},
            )
            .ok()
            .context("a fresh connection")?;
        for workspace in [WORKSPACE, SECOND] {
            broker
                .subscribe_workspace(
                    &registration,
                    WorkspaceSubscription {
                        workspace_id: workspace.to_string(),
                        project_id: None,
                    },
                )
                .ok()
                .context("a workspace subscription")?;
        }
        let ops = extensions.get::<WorkspaceOps>().context("operations")?;
        Ok(Self {
            fixture,
            service: bound.context("a bound service")?,
            tools: ToolRegistry::new(vec![Box::new(WorkspaceMcp::new(Some(ops)))])?,
            read: extensions.get::<WorkspaceRead>().context("read port")?,
            lease,
            events,
            _registration: registration,
        })
    }

    async fn tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let context = ToolContext {
            caller: Some(ToolCaller::ApiKey {
                user_id: USER.to_string(),
            }),
            ..ToolContext::default()
        };
        Ok(self
            .tools
            .call("gobby-workspaces", name, context, arguments)
            .await?)
    }

    /// The reply of a tool that must succeed.
    async fn done(&self, name: &str, arguments: Value) -> Result<Value> {
        let reply = self.tool(name, arguments).await?;
        anyhow::ensure!(reply["success"] == true, "{name}: {reply}");
        Ok(reply)
    }

    async fn socket(&self, name: &'static str, arguments: Value) -> Result<Value> {
        let caller = Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "fixture".into(),
        };
        let Value::Object(arguments) = arguments else {
            anyhow::bail!("arguments are an object");
        };
        self.service
            .execute(&caller, WorkspaceOperation { name, arguments })
            .await
            .map_err(|error| anyhow::anyhow!("{name}: {}: {}", error.code, error.reason))
    }

    fn sequence(&self) -> Option<u64> {
        self.lease.inventory_snapshot()["seq"].as_u64()
    }

    /// Every event published since the last call, without its clock and sequence fields.
    async fn heard(&mut self) -> Result<Vec<Value>> {
        self.read
            .publish(
                &WORKSPACE.to_string(),
                WorkspaceEventScope::Global,
                json!({"type": "workspace_event", "kind": "marker"}),
            )
            .await;
        let mut heard = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), self.events.recv())
                .await
                .context("the marker arrives")?
                .context("the connection stays open")?;
            let event: Value = serde_json::from_str(frame.to_text()?)?;
            if event["kind"] == "marker" {
                return Ok(heard);
            }
            assert_eq!(event["type"], "workspace_event");
            assert!(event["timestamp"].is_string() && event["seq"].is_u64());
            heard.push(json!({
                "kind": event["kind"], "workspace_id": event["workspace_id"],
                "project_id": event["project_id"], "workspace": event["workspace"],
                "tabs": event["tabs"], "panes": event["panes"],
            }));
        }
    }
}

/// The event `rows` are announced with. A tool reply names a pane's unset role as null;
/// an event leaves it out.
fn event(kind: &str, workspace: Uuid, project: Option<Uuid>, rows: Value) -> Value {
    let mut event = json!({"kind": kind, "workspace_id": workspace, "project_id": project,
        "workspace": null, "tabs": [], "panes": []});
    for (name, value) in rows.as_object().into_iter().flatten() {
        event[name.as_str()] = value.clone();
    }
    for pane in event["panes"].as_array_mut().into_iter().flatten() {
        if let Some(pane) = pane.as_object_mut()
            && pane.get("role") == Some(&Value::Null)
        {
            pane.remove("role");
        }
    }
    event
}

fn refusal(code: &str, reason: impl Into<String>) -> Value {
    json!({"success": false, "code": code, "error": reason.into()})
}

/// Every workspace, tab and pane row.
async fn rows(desk: &Desk) -> Result<String> {
    Ok(desk
        .fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT jsonb_agg(to_jsonb(w) ORDER BY w.id) FROM workspaces w)::text
                 || (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM workspace_tabs t)::text
                 || (SELECT jsonb_agg(to_jsonb(p) ORDER BY p.id) FROM workspace_panes p)::text",
            &[],
        )
        .await?
        .get(0))
}

fn ids(rows: &Value) -> Vec<&str> {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str())
        .collect()
}

#[tokio::test]
async fn create_answers_the_named_workspace_and_announces_only_a_new_row() -> Result<()> {
    let desk = Desk::new().await?;
    let before = desk.sequence().context("sequence")?;
    let made = desk
        .done("create_workspace", json!({"name": "Third"}))
        .await?;
    assert_eq!(made["workspace"]["name"], "Third");
    assert_eq!(made["workspace"]["ref"], 0, "the lowest free ref");
    assert_eq!(desk.sequence(), Some(before + 1));
    let again = desk
        .done("create_workspace", json!({"name": "Third"}))
        .await?;
    assert_eq!(again, made);
    let same = desk
        .socket("workspace.create", json!({"name": "Third"}))
        .await?;
    assert_eq!(same, made["workspace"]);
    assert_eq!(desk.sequence(), Some(before + 1));
    assert_eq!(
        desk.tool(
            "create_workspace",
            json!({"name": "Away", "node": "remote"})
        )
        .await?,
        refusal(
            "invalid_op",
            "Workspace ops on node 9 (remote) run on that node"
        )
    );
    Ok(())
}

#[tokio::test]
async fn renames_answer_and_announce_the_renamed_row() -> Result<()> {
    let mut desk = Desk::new().await?;
    let workspace = desk
        .done(
            "rename_workspace_item",
            json!({"ref": WORKSPACE, "name": "Renamed"}),
        )
        .await?["workspace"]
        .clone();
    assert_eq!(workspace["name"], "Renamed");
    let tab = desk
        .done(
            "rename_workspace_item",
            json!({"ref": "1:1:1", "name": "T"}),
        )
        .await?["tab"]
        .clone();
    assert_eq!((&tab["id"], &tab["title"]), (&json!(TAB), &json!("T")));
    let pane = desk
        .done("rename_workspace_item", json!({"ref": RIGHT, "name": "P"}))
        .await?["pane"]
        .clone();
    assert_eq!((&pane["id"], &pane["label"]), (&json!(RIGHT), &json!("P")));
    assert_eq!(pane.get("role"), Some(&Value::Null));
    assert_eq!(
        desk.heard().await?,
        [
            event(
                "workspace.renamed",
                WORKSPACE,
                None,
                json!({"workspace": workspace})
            ),
            event(
                "tab.renamed",
                WORKSPACE,
                Some(PROJECT),
                json!({"tabs": [tab]})
            ),
            event("pane.renamed", WORKSPACE, None, json!({"panes": [pane]})),
        ]
    );

    let cleared = desk.socket("tab.rename", json!({"tab": TAB, "title": null}));
    assert_eq!(cleared.await?["title"], Value::Null);
    let cleared = desk.socket("pane.rename", json!({"pane": RIGHT, "label": null}));
    assert_eq!(cleared.await?["label"], Value::Null);
    let named = desk.socket(
        "workspace.rename",
        json!({"workspace": WORKSPACE, "name": "Again"}),
    );
    assert_eq!(named.await?["name"], "Again");
    assert_eq!(desk.heard().await?.len(), 3);

    assert_eq!(
        desk.tool("rename_workspace_item", json!({"ref": WORKSPACE}))
            .await?,
        refusal("invalid_op", "A workspace rename needs a name")
    );
    assert_eq!(
        desk.tool(
            "rename_workspace_item",
            json!({"ref": WORKSPACE, "name": "Second"})
        )
        .await?,
        refusal("invalid_op", "Workspace name 'Second' is taken")
    );
    assert!(
        desk.heard().await?.is_empty(),
        "a refusal publishes nothing"
    );
    Ok(())
}

#[tokio::test]
async fn a_node_selects_the_machine_of_a_lone_ref_or_a_name_only() -> Result<()> {
    let desk = Desk::new().await?;
    for reference in [json!(WORKSPACE), json!("1:1")] {
        let found = desk
            .done(
                "get_workspace",
                json!({"workspace": reference, "node": "remote"}),
            )
            .await?;
        assert_eq!(found["workspace"]["id"], json!(WORKSPACE));
        assert_eq!(found["panes"][0].get("role"), Some(&Value::Null));
    }
    let renamed = desk
        .done(
            "rename_workspace_item",
            json!({"ref": TAB, "name": "T", "node": "remote"}),
        )
        .await?;
    assert_eq!(renamed["tab"]["title"], "T");

    for (reference, node, expected) in [
        (
            "1",
            "remote",
            refusal(
                "invalid_op",
                "Workspace ops on node 9 (remote) run on that node",
            ),
        ),
        (
            "Fixture",
            "9",
            refusal("not_found", "Workspace 'Fixture' not found"),
        ),
        (
            "Fixture",
            "absent",
            refusal("not_found", "Node 'absent' not found"),
        ),
    ] {
        for (tool, arguments) in [
            (
                "get_workspace",
                json!({"workspace": reference, "node": node}),
            ),
            (
                "rename_workspace_item",
                json!({"ref": reference, "name": "N", "node": node}),
            ),
        ] {
            assert_eq!(
                desk.tool(tool, arguments).await?,
                expected,
                "{tool} {reference}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn tab_moves_tell_both_workspaces() -> Result<()> {
    let mut desk = Desk::new().await?;
    let change = desk
        .done("move_tab", json!({"tab": SIDE_TAB, "position": 0}))
        .await?;
    assert_eq!(
        ids(&change["tabs"]),
        [SIDE_TAB, TAB, OTHER_TAB].map(|id| id.to_string())
    );
    assert_eq!(
        [
            &change["panes"],
            &change["removed_tabs"],
            &change["removed_panes"]
        ],
        [&json!([]); 3]
    );
    // The moved rows name two projects, so the event names none.
    assert_eq!(
        desk.heard().await?,
        [event(
            "tab.moved",
            WORKSPACE,
            None,
            json!({"tabs": change["tabs"]})
        )]
    );

    let away = desk
        .done(
            "move_tab",
            json!({"tab": SIDE_TAB, "position": 0, "workspace": SECOND}),
        )
        .await?;
    assert_eq!(away["tabs"][0]["workspace_id"], json!(SECOND));
    assert_eq!(
        desk.heard().await?,
        [
            event(
                "tab.moved",
                SECOND,
                Some(PROJECT),
                json!({"tabs": away["tabs"]})
            ),
            event(
                "tab.moved",
                WORKSPACE,
                Some(PROJECT),
                json!({"tabs": away["tabs"]})
            ),
        ]
    );

    let order = json!({"workspace": WORKSPACE, "order": [OTHER_TAB, TAB]});
    let ordered = desk.socket("tab.reorder", order).await?;
    assert_eq!(
        ids(&ordered["tabs"]),
        [OTHER_TAB, TAB].map(|id| id.to_string())
    );
    assert_eq!(
        desk.heard().await?,
        [event(
            "tab.moved",
            WORKSPACE,
            None,
            json!({"tabs": ordered["tabs"]})
        )]
    );
    Ok(())
}

#[tokio::test]
async fn pane_layout_changes_answer_and_announce_their_tabs() -> Result<()> {
    let mut desk = Desk::new().await?;
    let swapped = desk
        .done("swap_panes", json!({"pane": LEFT, "other": RIGHT}))
        .await?["tab"]
        .clone();
    assert_eq!(
        swapped["layout"]["children"],
        json!([leaf(RIGHT), leaf(LEFT)])
    );
    let resized = desk
        .socket("pane.resize", json!({"pane": LEFT, "ratio": 0.25}))
        .await?;
    assert_ne!(resized["layout"]["ratio"], json!(0.5));
    let tiled = desk
        .done(
            "rebalance_tab",
            json!({"tab": "Main", "workspace": WORKSPACE, "rows": 48, "columns": 200,
                "layout": "tiled", "seats": [{"name": "a", "pane": "1:1:1"}, {"name": "b"}]}),
        )
        .await?;
    assert_eq!(tiled["tab"]["id"], json!(TAB));
    assert_eq!(tiled["tiled"], json!(["a"]));
    assert_eq!(
        tiled["skipped"],
        json!([{"seat": "b", "reason": "pane_missing"}])
    );
    assert_eq!(
        desk.heard().await?,
        [
            ("pane.swapped", swapped),
            ("pane.resized", resized),
            ("pane.resized", tiled["tab"].clone()),
        ]
        .map(|(kind, tab)| event(kind, WORKSPACE, Some(PROJECT), json!({"tabs": [tab]})))
    );

    for (tool, arguments, expected) in [
        (
            "swap_panes",
            json!({"pane": LEFT, "other": SIDE}),
            refusal("invalid_op", "Only panes in the same tab can swap"),
        ),
        (
            "swap_panes",
            json!({"pane": TAB, "other": SIDE}),
            refusal("invalid_ref", format!("'{TAB}' does not name a pane")),
        ),
        (
            "move_tab",
            json!({"tab": WORKSPACE, "position": 0}),
            refusal("invalid_ref", format!("'{WORKSPACE}' does not name a tab")),
        ),
        (
            "move_pane",
            json!({"pane": LEFT, "tab": OTHER_TAB}),
            refusal("invalid_move", "destination belongs to another project"),
        ),
        (
            "rebalance_tab",
            json!({"tab": "None", "workspace": "Fixture", "rows": 24}),
            refusal(
                "invalid_ref",
                "Workspace 'Fixture' needs exactly one tab titled 'None'; 0 tabs have that title",
            ),
        ),
        (
            "swap_panes",
            json!({"pane": REMOTE_WORKSPACE, "other": SIDE}),
            refusal(
                "invalid_op",
                "Workspace ops on node 9 (remote) run on that node",
            ),
        ),
    ] {
        assert_eq!(desk.tool(tool, arguments).await?, expected);
    }
    assert!(
        desk.heard().await?.is_empty(),
        "a refusal publishes nothing"
    );
    Ok(())
}

#[tokio::test]
async fn a_pane_move_gives_each_workspace_its_own_tabs_and_removes_the_emptied_tab() -> Result<()> {
    let mut desk = Desk::new().await?;
    desk.done(
        "move_tab",
        json!({"tab": SIDE_TAB, "position": 0, "workspace": SECOND}),
    )
    .await?;
    desk.heard().await?;

    let moved = desk
        .done(
            "move_pane",
            json!({"pane": RIGHT, "tab": SIDE_TAB, "beside": SIDE, "axis": "vertical"}),
        )
        .await?;
    let tab = |change: &Value, id: Uuid| {
        change["tabs"]
            .as_array()
            .and_then(|tabs| tabs.iter().find(|tab| tab["id"] == json!(id)))
            .cloned()
            .with_context(|| format!("tab {id} in {change}"))
    };
    let (source, destination) = (tab(&moved, TAB)?, tab(&moved, SIDE_TAB)?);
    assert_eq!(source["layout"], leaf(LEFT));
    assert_eq!(ids(&moved["panes"]), [RIGHT.to_string()]);
    assert_eq!(
        desk.heard().await?,
        [
            event(
                "pane.moved",
                SECOND,
                Some(PROJECT),
                json!({"tabs": [destination], "panes": moved["panes"]})
            ),
            event(
                "pane.moved",
                WORKSPACE,
                Some(PROJECT),
                json!({"tabs": [source], "panes": moved["panes"]})
            ),
        ]
    );

    let emptied = desk
        .done("move_pane", json!({"pane": LEFT, "tab": SIDE_TAB}))
        .await?;
    assert_eq!(ids(&emptied["removed_tabs"]), [TAB.to_string()]);
    let heard = desk.heard().await?;
    assert_eq!(heard.len(), 3);
    // The source keeps no tab of its own here, yet it still learns which pane left.
    assert_eq!(
        heard[1],
        event(
            "pane.moved",
            WORKSPACE,
            None,
            json!({"panes": emptied["panes"]})
        )
    );
    assert_eq!(
        heard[2],
        event(
            "tab.removed",
            WORKSPACE,
            Some(PROJECT),
            json!({"tabs": emptied["removed_tabs"]})
        )
    );
    Ok(())
}

#[tokio::test]
async fn focus_is_stored_silently_as_a_hint_and_requested_by_a_select() -> Result<()> {
    let mut desk = Desk::new().await?;
    let hinted = desk
        .socket(
            "workspace.set_focus_hints",
            json!({"workspace": WORKSPACE, "project_id": PROJECT, "tab": TAB, "pane": RIGHT}),
        )
        .await?;
    assert_eq!(hinted[0]["focused_tab_id"], json!(TAB));
    assert_eq!(hinted[1]["focused_pane_id"], json!(RIGHT));
    let selected = desk
        .socket(
            "workspace.select",
            json!({"workspace": WORKSPACE, "tab": TAB}),
        )
        .await?;
    assert_eq!(selected[1]["focused_pane_id"], json!(RIGHT));
    let onto = desk
        .socket(
            "workspace.select",
            json!({"workspace": WORKSPACE, "tab": TAB, "pane": LEFT}),
        )
        .await?;
    assert_eq!(onto[1]["focused_pane_id"], json!(LEFT));
    let cleared = desk
        .socket(
            "workspace.set_focus_hints",
            json!({"workspace": WORKSPACE, "project_id": null, "tab": null, "pane": null}),
        )
        .await?;
    assert_eq!(cleared[1], Value::Null);
    let focus = |kind, rows: &Value| {
        event(
            kind,
            WORKSPACE,
            Some(PROJECT),
            json!({"workspace": rows[0], "tabs": [rows[1]]}),
        )
    };
    assert_eq!(
        desk.heard().await?,
        [
            focus("focus_hints", &hinted),
            focus("focus_requested", &selected),
            focus("focus_requested", &onto),
            event(
                "focus_hints",
                WORKSPACE,
                None,
                json!({"workspace": cleared[0]})
            ),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn an_operation_sweeps_dead_panes_first_and_refuses_a_spawn_in_flight() -> Result<()> {
    let mut desk = Desk::new().await?;
    desk.fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state = 'exited' WHERE id = $1",
            &[&Uuid::from_u128(202)],
        )
        .await?;
    let renamed = desk
        .done(
            "rename_workspace_item",
            json!({"ref": TAB, "name": "Swept"}),
        )
        .await?;
    assert_eq!(renamed["tab"]["layout"], leaf(LEFT));
    let heard = desk.heard().await?;
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert_eq!(heard[0]["kind"], "pane.removed");
    assert_eq!(ids(&heard[0]["panes"]), [RIGHT.to_string()]);
    assert_eq!(heard[1]["kind"], "tab.renamed");

    // The entry sweep removes the named pane itself, so the reference no longer resolves.
    desk.fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state = 'exited' WHERE id = $1",
            &[&Uuid::from_u128(203)],
        )
        .await?;
    assert_eq!(
        desk.tool("swap_panes", json!({"pane": SIDE, "other": LEFT}))
            .await?,
        refusal(
            "not_found",
            format!("No workspace, tab, or pane has id {SIDE}")
        )
    );

    let reserved = json!({"kind": "split", "axis": "horizontal", "ratio": 0.5,
        "children": [leaf(LEFT), leaf(PYTHON_PANE)]});
    desk.fixture
        .pool
        .get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal)
                 VALUES ('{PYTHON_PANE}', '{TAB}', 4, true);
             UPDATE workspace_tabs SET layout = '{reserved}' WHERE id = '{TAB}';"
        ))
        .await?;
    let busy = refusal(
        "busy",
        format!("Pane {PYTHON_PANE} has a spawn in flight; retry"),
    );
    for (tool, arguments) in [
        ("swap_panes", json!({"pane": LEFT, "other": PYTHON_PANE})),
        ("rebalance_tab", json!({"tab": TAB, "rows": 24})),
        ("move_tab", json!({"tab": TAB, "position": 1})),
        (
            "move_pane",
            json!({"pane": PYTHON_PANE, "tab": TAB, "beside": LEFT}),
        ),
    ] {
        assert_eq!(desk.tool(tool, arguments).await?, busy, "{tool}");
    }
    Ok(())
}
