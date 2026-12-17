use std::sync::{Arc, Mutex};

use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{FIRST, Fixture, HOME, PROJECT, SECOND};
use crate::{
    SpawnOwners, Uncertain, WorkspaceEventScope, WorkspaceMcp, WorkspaceMcpScope, WorkspaceOpError,
    WorkspaceOpService, WorkspaceOperation, WorkspaceOps, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot, WorkspaceReadSweeper, WorkspaceSubscription,
};

#[derive(Clone, Default)]
struct Owners(Arc<Mutex<Vec<Vec<Uuid>>>>);

impl SpawnOwners for Owners {
    async fn workspace_spawns_in_flight(&self, panes: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        self.0.lock().unwrap().push(panes.to_vec());
        Err(Uncertain)
    }

    async fn terminal_spawns_in_doubt(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        panic!("the sweep should only probe NULL pane candidates");
    }
}

struct ReadPorts(WorkspaceReadSweeper<Owners>);

impl WorkspaceReadPorts for ReadPorts {
    fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, _: Value) {
        panic!("snapshot fixture has no subscription");
    }

    fn read(
        &self,
        selection: WorkspaceReadSelection,
        _confined: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        Box::pin(async move {
            assert_eq!(selection.workspace.as_deref(), Some(HOME));
            let _change = self
                .0
                .sweep(HOME.parse().unwrap(), selection.sweep_dead_panes)
                .await?;
            Ok(WorkspaceReadSnapshot {
                workspace: json!({ "id": HOME, "default_project_id": PROJECT }),
                tabs: vec![],
                panes: vec![],
                watermark: Value::Null,
            })
        })
    }

    fn subscribe(
        &self,
        _: WsConnectionId,
        _: &dyn WsSender,
        _: WorkspaceSubscription,
    ) -> Result<(), PublishRefused> {
        panic!("snapshot must not subscribe");
    }
}

impl WorkspaceOpService for ReadPorts {
    fn execute<'a>(
        &'a self,
        _: &'a Caller,
        _: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        panic!("the fixture uses workspace_snapshot for WebSocket reads");
    }

    fn execute_mcp<'a>(
        &'a self,
        scope: &'a WorkspaceMcpScope,
        operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            assert_eq!(operation.name, "get_workspace");
            assert_eq!(operation.arguments["workspace"], HOME);
            let _change = self
                .0
                .sweep(HOME.parse().unwrap(), scope.sweep_dead_panes)
                .await?;
            Ok(json!({ "workspace": { "id": HOME } }))
        })
    }
}

#[derive(Default)]
struct Socket(Mutex<Vec<WsFrame>>);

impl WsSender for Socket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.0.lock().unwrap().push(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("snapshot must not close the connection");
    }
}

async fn ws_snapshot(ws: &WorkspaceRead, caller: Caller) {
    let socket = Arc::new(Socket::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender: socket.clone(),
    };
    ws.handle(
        &connection,
        &json!({ "type": "workspace_snapshot", "request_id": "sweep-proof", "workspace": HOME }),
    )
    .await
    .expect("send snapshot");
    let frames = socket.0.lock().unwrap();
    let [WsFrame::Text(reply)] = frames.as_slice() else {
        panic!("expected one snapshot frame");
    };
    let reply: Value = serde_json::from_str(reply).unwrap();
    assert_eq!(reply["type"], "workspace_snapshot", "{reply}");
    assert_eq!(reply["workspace"]["id"], HOME);
}

async fn mcp_snapshot(mcp: &ToolRegistry, caller: ToolCaller, session_id: Option<String>) {
    let reply = mcp
        .call(
            "gobby-workspaces",
            "get_workspace",
            ToolContext {
                caller: Some(caller),
                session_id,
                ..ToolContext::default()
            },
            json!({ "workspace": HOME }),
        )
        .await
        .expect("dispatch MCP workspace read");
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["workspace"]["id"], HOME);
}

#[tokio::test]
async fn workspace_read_sweep_hands_off_with_both_routes() -> anyhow::Result<()> {
    for operator_reads_ws in [true, false] {
        let fixture = Fixture::new().await?;
        fixture
            .seed(&format!(
                "UPDATE terminals SET state = 'exited' WHERE id =
                    (SELECT terminal_id FROM workspace_panes WHERE id = '{FIRST}');
                 UPDATE workspace_panes SET terminal_id = NULL WHERE id = '{SECOND}';"
            ))
            .await?;
        let owners = Owners::default();
        let before = fixture.snapshot().await?;
        for (ws_native, mcp_native) in [(false, false), (true, false), (false, true)] {
            assert!(
                WorkspaceReadSweeper::bind(
                    fixture.pool.clone(),
                    owners.clone(),
                    ws_native,
                    mcp_native,
                )
                .is_none()
            );
        }
        let service = Arc::new(ReadPorts(
            WorkspaceReadSweeper::bind(fixture.pool.clone(), owners.clone(), true, true)
                .expect("joint Native handoff must bind the shared sweeper"),
        ));
        let ws = WorkspaceRead::new(service.clone());
        let mcp = ToolRegistry::new(vec![Box::new(WorkspaceMcp::new(Some(Arc::new(
            WorkspaceOps::new(service),
        ))))])?;

        ws_snapshot(
            &ws,
            Caller::BrowserConfined(Confinement {
                user_id: "user".into(),
                project_id: PROJECT.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }),
        )
        .await;
        mcp_snapshot(
            &mcp,
            ToolCaller::Session {
                session_id: "session".into(),
                user_id: None,
                project_id: PROJECT.into(),
            },
            Some("session".into()),
        )
        .await;
        assert!(owners.0.lock().unwrap().is_empty());
        assert_eq!(fixture.snapshot().await?, before);

        if operator_reads_ws {
            ws_snapshot(
                &ws,
                Caller::ApiKey {
                    user_id: "user".into(),
                    machine_id: "machine".into(),
                    key_id: "key".into(),
                },
            )
            .await;
        } else {
            mcp_snapshot(
                &mcp,
                ToolCaller::ApiKey {
                    user_id: "user".into(),
                },
                None,
            )
            .await;
        }
        assert_eq!(*owners.0.lock().unwrap(), [vec![SECOND.parse::<Uuid>()?]]);
        let after = fixture.snapshot().await?;
        let panes = after["panes"].as_array().unwrap();
        assert!(!panes.iter().any(|pane| pane["id"] == FIRST));
        let retained = panes.iter().find(|pane| pane["id"] == SECOND).unwrap();
        assert_eq!(retained.get("terminal_id"), Some(&Value::Null));
    }
    Ok(())
}
