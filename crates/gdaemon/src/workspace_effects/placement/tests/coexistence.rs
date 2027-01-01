use std::sync::Arc;

use gobby_terminals::{SpawnOwners, WorkspaceReadSweeper};

use crate::workspace_effects::owners::CoexistingOwners;

use super::*;

pub(super) const PYTHON_PANE: Uuid = Uuid::from_u128(31);
/// Reported in doubt only when asked for alone, so the doubt first shows at a kill.
pub(super) const IN_DOUBT: Uuid = Uuid::from_u128(34);
const DEAD_PANE: Uuid = Uuid::from_u128(32);
const DEAD_TERMINAL: Uuid = Uuid::from_u128(33);

pub(super) struct PythonReservation;

impl SpawnOwners for PythonReservation {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(ids
            .iter()
            .copied()
            .filter(|id| *id == PYTHON_PANE)
            .collect())
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        Ok(if ids == [IN_DOUBT] {
            vec![IN_DOUBT]
        } else {
            Vec::new()
        })
    }
}

async fn add_python_reservation_and_dead_pane(pool: &Pool) -> Result<()> {
    let mut dead = pending();
    dead.id = DEAD_TERMINAL;
    dead.spawn_key = Some("fixture-dead-control".into());
    dead.state = State::Exited;
    let layout = json!({"kind": "split", "axis": "horizontal", "ratio": 0.5, "children": [
        {"kind": "pane", "pane_id": ATTEMPT.pane_id},
        {"kind": "split", "axis": "vertical", "ratio": 0.5, "children": [
            {"kind": "pane", "pane_id": PYTHON_PANE},
            {"kind": "pane", "pane_id": DEAD_PANE}
        ]}
    ]});
    pool.transaction(None, async |tx| {
        repository::insert(tx, &dead).await?;
        tx.execute(
            "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
             VALUES ($1, $2, 2, NULL, true), ($3, $2, 3, $4, false)",
            &[&PYTHON_PANE, &TAB, &DEAD_PANE, &DEAD_TERMINAL],
        )
        .await?;
        tx.execute(
            "UPDATE workspace_tabs SET layout = $1::text::jsonb WHERE id = $2",
            &[&layout.to_string(), &TAB],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn visible_panes(pool: &Pool) -> Result<Vec<Uuid>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id FROM workspace_panes WHERE tab_id = $1 ORDER BY id",
            &[&TAB],
        )
        .await?;
    rows.into_iter().map(|row| Ok(row.try_get(0)?)).collect()
}

#[tokio::test]
async fn shared_sweep_preserves_both_reservations_after_native_owner_restore() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Pending).await?;
    add_python_reservation_and_dead_pane(&fixture.pool).await?;
    let pool = Arc::new(Fixture::connect(&fixture.db)?);
    let native = Arc::new(SpawnOccupancy::default());
    restore(&pool, MACHINE, &native, ready(Ok(Vec::new()))).await?;

    for (ws, mcp) in [(false, false), (true, false), (false, true)] {
        assert!(
            WorkspaceReadSweeper::bind(
                Arc::clone(&pool),
                CoexistingOwners {
                    python: PythonReservation,
                    native: Arc::clone(&native)
                },
                ws,
                mcp,
            )
            .is_none()
        );
    }
    assert_eq!(
        visible_panes(&pool).await?,
        [ATTEMPT.pane_id, PYTHON_PANE, DEAD_PANE]
    );

    let service = WorkspaceReadSweeper::bind(
        Arc::clone(&pool),
        CoexistingOwners {
            python: PythonReservation,
            native,
        },
        true,
        true,
    )
    .context("joint native selection binds one read sweeper")?;
    service
        .sweep(WORKSPACE, true)
        .await
        .map_err(|error| anyhow::anyhow!(error.reason))?;
    assert_eq!(visible_panes(&pool).await?, [ATTEMPT.pane_id, PYTHON_PANE]);
    assert_eq!(read_attempt(&pool).await?.state, State::Pending);
    Ok(())
}

#[tokio::test]
async fn joint_workspace_routes_share_the_restored_read_service() -> Result<()> {
    use gobby_core::admission::Caller;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::Extensions;
    use gobby_core::family::websocket::{WsConnection, WsConnectionId};
    use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
    use gobby_terminals::ws::{TerminalHandle, TerminalLease};
    use gobby_terminals::{WorkspaceMcp, WorkspaceOps, WorkspaceRead, WorkspaceReadStore};

    use crate::websocket::broker::BroadcastBroker;
    use crate::workspace_effects::{composition::WorkspaceRoutes, read_service::ReadService};

    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Pending).await?;
    add_python_reservation_and_dead_pane(&fixture.pool).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE workspaces SET name = 'default' WHERE id = $1",
            &[&WORKSPACE],
        )
        .await?;
    let pool = Arc::new(Fixture::connect(&fixture.db)?);
    let native = Arc::new(SpawnOccupancy::default());
    restore(&pool, MACHINE, &native, ready(Ok(Vec::new()))).await?;

    let terminal = Arc::new(TerminalHandle::default());
    let lease = TerminalLease::new(Arc::new(NoHost));
    terminal.bind(lease.clone());
    let broker = BroadcastBroker::default();
    let install = |routes: WorkspaceRoutes| {
        let mut extensions = Extensions::new();
        routes.install(
            &mut extensions,
            Arc::clone(&pool),
            CoexistingOwners {
                python: PythonReservation,
                native: Arc::clone(&native),
            },
            |sweeper, fence| {
                Some(Arc::new(ReadService {
                    store: WorkspaceReadStore::new(Arc::clone(&pool), MACHINE),
                    sweeper,
                    terminal: Arc::clone(&terminal),
                    broker: broker.clone(),
                    fence,
                }))
            },
        );
        extensions
    };
    use RouteBackend::{Native, Proxy};
    for routes in [
        WorkspaceRoutes::default(),
        WorkspaceRoutes {
            ws: Native,
            mcp: Proxy,
        },
        WorkspaceRoutes {
            ws: Proxy,
            mcp: Native,
        },
    ] {
        let extensions = install(routes);
        assert!(extensions.get::<WorkspaceRead>().is_none());
        assert!(extensions.get::<WorkspaceOps>().is_none());
    }
    assert_eq!(
        visible_panes(&pool).await?,
        [ATTEMPT.pane_id, PYTHON_PANE, DEAD_PANE]
    );

    let extensions = install(WorkspaceRoutes {
        ws: Native,
        mcp: Native,
    });
    let ops = extensions.get::<WorkspaceOps>().context("MCP operations")?;
    let read = extensions.get::<WorkspaceRead>().context("WS read port")?;
    assert_confined_targets_are_opaque(&pool, &read).await?;
    let tool_registry = ToolRegistry::new(vec![Box::new(WorkspaceMcp::new(Some(ops)))])?;
    let context = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.to_string(),
        }),
        ..ToolContext::default()
    };
    assert_native_node_inventory(&pool, &tool_registry, &context).await?;
    for (tool, arguments) in [
        ("get_workspace", json!({})),
        ("get_workspace", json!({"workspace": null})),
        ("get_workspace", json!({"workspace": 7})),
        ("get_workspace", json!({"workspace": WORKSPACE, "node": 7})),
        ("list_workspaces", json!({"node": 7})),
    ] {
        let result = tool_registry
            .call("gobby-workspaces", tool, context.clone(), arguments)
            .await;
        assert!(
            matches!(result, Err(ToolError::InvalidArguments(_))),
            "{result:?}"
        );
    }
    let blank = tool_registry
        .call(
            "gobby-workspaces",
            "get_workspace",
            context.clone(),
            json!({"workspace": " "}),
        )
        .await?;
    assert_eq!(blank["success"], false);
    assert_eq!(blank["code"], "invalid_op");
    assert_eq!(
        visible_panes(&pool).await?,
        [ATTEMPT.pane_id, PYTHON_PANE, DEAD_PANE]
    );
    let mcp = tool_registry
        .call(
            "gobby-workspaces",
            "get_workspace",
            context,
            json!({"workspace": WORKSPACE}),
        )
        .await?;
    assert_eq!(mcp["success"], true);
    assert_eq!(visible_panes(&pool).await?, [ATTEMPT.pane_id, PYTHON_PANE]);

    let sender = Arc::new(SnapshotSocket::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "fixture".into(),
        },
        sender: sender.clone(),
    };
    read.handle(
        &connection,
        &json!({"type": "workspace_snapshot", "request_id": "shared", "workspace": WORKSPACE}),
    )
    .await
    .map_err(|_| anyhow::anyhow!("snapshot was not delivered"))?;
    let ws = sender.0.lock().unwrap().take().context("snapshot frame")?;
    assert_eq!(ws["type"], "workspace_snapshot");
    assert_eq!(ws["workspace"], mcp["workspace"]);
    assert_eq!(ws["tabs"], mcp["tabs"]);
    // A tool reply names a pane's unset role as null; the socket leaves it out.
    let mut panes = ws["panes"].clone();
    for pane in panes.as_array_mut().into_iter().flatten() {
        assert_eq!(pane.get("role"), None);
        pane["role"] = serde_json::Value::Null;
    }
    assert_eq!(panes, mcp["panes"]);
    assert_eq!(ws["snapshot"], lease.inventory_snapshot());
    assert!(ws["snapshot"]["seq"].as_u64().is_some_and(|seq| seq > 0));
    assert_label_event(&broker, &read, &ws).await?;
    assert_locked_read_frees_the_fence(&fixture, &read, &connection, &sender).await
}

async fn assert_native_node_inventory(
    pool: &Pool,
    registry: &gobby_core::mcp::ToolRegistry,
    context: &gobby_core::mcp::ToolContext,
) -> Result<()> {
    let remote = Uuid::from_u128(81);
    let foreign_owner = Uuid::from_u128(91);
    let foreign_node = Uuid::from_u128(92);
    let conn = pool.get().await?;
    conn.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'foreign-inventory@example.test', 'Foreign', 'fixture')",
        &[&foreign_owner],
    )
    .await?;
    conn.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'foreign', $2)",
        &[&foreign_node, &foreign_owner],
    )
    .await?;
    conn.execute(
        "UPDATE machines SET first_seen = '2026-01-01 00:00:00+00',
         last_seen = '2026-01-01 00:00:00+00',
         label = CASE WHEN id = $2 THEN 'Builder' ELSE NULL END
         WHERE id IN ($1, $2)",
        &[&MACHINE, &remote],
    )
    .await?;
    drop(conn);

    let inventory = registry
        .call("gobby-workspaces", "list_nodes", context.clone(), json!({}))
        .await?;
    let nodes = inventory["nodes"].as_array().context("nodes array")?;
    assert_eq!(inventory["success"], true);
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["id"], json!(MACHINE));
    assert_eq!(nodes[0]["local"], true);
    assert_eq!(
        nodes[1],
        json!({
            "id": remote, "hostname": "remote", "os": null, "label": "Builder",
            "tailscale_name": null, "owner_user_id": USER,
            "first_seen": "2026-01-01T00:00:00+00:00", "last_seen": "2026-01-01T00:00:00+00:00",
            "ref": 9, "local": false,
        })
    );
    for selector in [
        remote.to_string(),
        "9".into(),
        "remote".into(),
        "Builder".into(),
    ] {
        let selected = registry
            .call(
                "gobby-workspaces",
                "list_nodes",
                context.clone(),
                json!({"node": selector}),
            )
            .await?;
        assert_eq!(selected, json!({"success": true, "nodes": [&nodes[1]]}));
    }
    for selector in [foreign_node.to_string(), Uuid::from_u128(93).to_string()] {
        let refused = registry
            .call(
                "gobby-workspaces",
                "list_nodes",
                context.clone(),
                json!({"node": selector}),
            )
            .await?;
        assert_eq!(
            refused,
            json!({
                "success": false, "code": "not_found", "error": format!("Node '{selector}' not found")
            })
        );
    }
    let overflow = "2147483648";
    let conn = pool.get().await?;
    conn.execute(
        "UPDATE machines SET label = CASE WHEN id = $1 THEN '+9' ELSE $3 END
         WHERE id IN ($1, $2)",
        &[&MACHINE, &remote, &overflow],
    )
    .await?;
    drop(conn);
    let signed = registry
        .call(
            "gobby-workspaces",
            "list_nodes",
            context.clone(),
            json!({"node": "+9"}),
        )
        .await?;
    assert_eq!(signed["nodes"][0]["id"], json!(MACHINE));
    let oversized_ref = registry
        .call(
            "gobby-workspaces",
            "list_nodes",
            context.clone(),
            json!({"node": overflow}),
        )
        .await?;
    assert_eq!(
        oversized_ref,
        json!({"success": false, "code": "not_found", "error": "Node '2147483648' not found"})
    );
    Ok(())
}

/// While another session keeps the workspace rows locked, a sweeping snapshot answers with an
/// error, and a publication waiting on the same fence goes out.
async fn assert_locked_read_frees_the_fence(
    fixture: &Fixture,
    read: &gobby_terminals::WorkspaceRead,
    connection: &gobby_core::family::websocket::WsConnection,
    sender: &SnapshotSocket,
) -> Result<()> {
    let holder = fixture.pool.get().await?;
    holder
        .batch_execute("BEGIN; LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE")
        .await?;
    let request =
        json!({"type": "workspace_snapshot", "request_id": "locked", "workspace": WORKSPACE});
    let workspace = WORKSPACE.to_string();
    let freed = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(
            read.handle(connection, &request),
            read.publish(
                &workspace,
                gobby_terminals::WorkspaceEventScope::Global,
                json!({"type": "workspace_event", "kind": "marker"}),
            ),
        )
    })
    .await;
    holder.batch_execute("ROLLBACK").await?;
    let (answered, ()) = freed.context("a locked snapshot read must free the fence")?;
    answered.map_err(|_| anyhow::anyhow!("the refusal was not delivered"))?;
    let frame = sender.0.lock().unwrap().take().context("refusal frame")?;
    assert_eq!(frame["type"], "workspace_error");
    assert_eq!(frame["code"], "terminal_failed");
    Ok(())
}

/// The served reader announces a pane's own row under the next lease sequence. A client
/// confined to one project does not hear it, because the event names no project.
async fn assert_label_event(
    broker: &crate::websocket::broker::BroadcastBroker,
    read: &gobby_terminals::WorkspaceRead,
    snapshot: &serde_json::Value,
) -> Result<()> {
    use futures_util::sink;
    use gobby_terminals::{WorkspaceEventScope, WorkspaceSubscription};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use crate::websocket::broker::ConnectionId;
    use crate::websocket::subscriptions::EntryMode;

    let mut clients = Vec::new();
    for (id, project_id) in [(41, None), (42, Some(PROJECT.to_string()))] {
        let (frames, received) = mpsc::unbounded_channel::<Message>();
        let registration = broker
            .register(
                ConnectionId::new(id),
                EntryMode::Direct,
                project_id.is_some(),
                sink::unfold(frames, |frames, frame| async move {
                    frames.send(frame).map_err(|_| ())?;
                    Ok::<_, ()>(frames)
                }),
                || {},
            )
            .ok()
            .context("a fresh connection")?;
        broker
            .subscribe_workspace(
                &registration,
                WorkspaceSubscription {
                    workspace_id: WORKSPACE.to_string(),
                    project_id,
                },
            )
            .ok()
            .context("a workspace subscription")?;
        clients.push((registration, received));
    }
    read.publish_pane_label(PYTHON_PANE).await;
    read.publish(
        &WORKSPACE.to_string(),
        WorkspaceEventScope::Global,
        json!({"type": "workspace_event", "kind": "marker"}),
    )
    .await;

    let mut heard = Vec::new();
    for (_registration, received) in &mut clients {
        let mut events = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .context("the marker arrives")?
                .context("the connection stays open")?;
            let event: serde_json::Value = serde_json::from_str(frame.to_text()?)?;
            if event["kind"] == "marker" {
                break;
            }
            events.push(event);
        }
        heard.push(events);
    }
    let row = snapshot["panes"]
        .as_array()
        .and_then(|panes| {
            panes
                .iter()
                .find(|pane| pane["id"] == PYTHON_PANE.to_string())
        })
        .context("the snapshot lists the pane")?;
    let [event] = heard[0].as_slice() else {
        anyhow::bail!("an unconfined client hears one label event: {heard:?}");
    };
    assert_eq!(event["kind"], "pane.renamed");
    assert_eq!(event["panes"], json!([row]));
    assert_eq!(
        event["seq"].as_u64(),
        snapshot["snapshot"]["seq"].as_u64().map(|seq| seq + 1)
    );
    assert!(heard[1].is_empty(), "a confined client hears nothing");
    Ok(())
}

async fn assert_confined_targets_are_opaque(
    pool: &Pool,
    read: &gobby_terminals::WorkspaceRead,
) -> Result<()> {
    use gobby_core::admission::{Caller, Confinement};
    use gobby_core::family::websocket::{WsConnection, WsConnectionId};

    let remote_machine = Uuid::from_u128(81);
    let remote_workspace = Uuid::from_u128(82);
    let absent_workspace = Uuid::from_u128(83);
    let caller_project = Uuid::from_u128(84);
    let db = pool.get().await?;
    db.execute(
        "INSERT INTO machines (id, ref, hostname, owner_user_id) VALUES ($1, 9, 'remote', $2)",
        &[&remote_machine, &USER],
    )
    .await?;
    db.execute(
        "INSERT INTO workspaces (id, machine_id, ref, name) VALUES ($1, $2, 1, 'Remote')",
        &[&remote_workspace, &remote_machine],
    )
    .await?;
    drop(db);

    let sender = Arc::new(SnapshotSocket::default());
    let connection = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BrowserConfined(Confinement {
            user_id: USER.to_string(),
            project_id: caller_project.to_string(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender: sender.clone(),
    };
    for kind in ["workspace_snapshot", "workspace_attach"] {
        for (target, node) in [
            (absent_workspace.to_string(), None),
            (WORKSPACE.to_string(), None),
            (remote_workspace.to_string(), None),
            ("9:1".into(), None),
            (WORKSPACE.to_string(), Some(remote_machine.to_string())),
        ] {
            let mut request = json!({"type": kind, "request_id": "opaque", "workspace": target});
            if let Some(node) = node {
                request["node"] = json!(node);
            }
            read.handle(&connection, &request)
                .await
                .map_err(|_| anyhow::anyhow!("workspace refusal was not delivered"))?;
            let reply = sender
                .0
                .lock()
                .unwrap()
                .take()
                .context("workspace refusal")?;
            assert_eq!(
                reply,
                json!({
                    "type": "workspace_error", "request_id": "opaque",
                    "code": "not_found", "reason": "Workspace not found",
                })
            );
        }
    }
    Ok(())
}

#[derive(Default)]
struct SnapshotSocket(std::sync::Mutex<Option<serde_json::Value>>);

impl gobby_core::family::websocket::WsSender for SnapshotSocket {
    fn subscribe_workspace(&self, _: &str, _: Option<&str>) -> Result<(), WsSendRefused> {
        panic!("a snapshot or rejected attach must not subscribe")
    }

    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("expected a JSON snapshot")
        };
        *self.0.lock().unwrap() = Some(serde_json::from_str(&text).unwrap());
        Box::pin(ready(Ok(())))
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("workspace snapshot must not close the socket")
    }
}

use gobby_core::family::websocket::{WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects,
};

pub(super) struct NoHost;

impl TerminalEffects for NoHost {
    fn terminal(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        panic!("workspace row read must not fetch a host terminal")
    }
    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("workspace row read uses its admitted machine")
    }
    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        panic!("workspace row read must not locate a host terminal")
    }
    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        panic!("workspace row read must not open a host terminal")
    }
    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        panic!("workspace row read must not fetch terminal history")
    }
    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        panic!("workspace row read must not create a host terminal")
    }
    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        panic!("workspace sweep may remove dead rows, not invoke the host")
    }
}
