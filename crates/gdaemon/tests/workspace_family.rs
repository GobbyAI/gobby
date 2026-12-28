//! Tests against the terminal family's registry and isolated public WS bridge.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::WsSchedule;
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::websocket::registry::{ClaimMatch, RegisteredClaim};
use gobby_terminals::{
    WorkspaceMcp, WorkspaceMcpActor, WorkspaceMcpScope, WorkspaceOpError, WorkspaceOpService,
    WorkspaceOperation, WorkspaceOps,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::terminal_family_ws::terminal_bridge;
use crate::mcp_runtime::ContextHandles;

const TERMINAL_FAMILY: &str = "terminal_ws";
const WORKSPACE_OP: &str = "workspace_op";
const READ_TYPES: [&str; 2] = ["workspace_attach", "workspace_snapshot"];
const WELCOME: &str = r#"{"type":"welcome"}"#;

#[derive(Default)]
struct RecordingWorkspaceOps(Mutex<Vec<WorkspaceOperation>>);

impl WorkspaceOpService for RecordingWorkspaceOps {
    fn execute<'a>(
        &'a self,
        _caller: &'a Caller,
        operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            let name = operation.name;
            self.0.lock().unwrap().push(operation);
            match name {
                "workspace.list" => Ok(json!([])),
                _ => Err(WorkspaceOpError::unavailable()),
            }
        })
    }
}

fn fixture_context(service: Arc<RecordingWorkspaceOps>) -> Arc<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(WorkspaceOps::new(service));
    Arc::new(ContextHandles::new(None, ConfigEpoch::unpublished()).context(extensions))
}

fn routes(backend: RouteBackend, context: Arc<FamilyContext>) -> RouteTable {
    let mut state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(
            AuthState::new("workspace-fixture".into(), None, Default::default())
                .expect("fixture auth"),
        ),
    );
    state.context = context;
    RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), backend)]),
        &state,
    )
}

fn workspace_claim(table: &RouteTable) -> &RegisteredClaim {
    let ClaimMatch::Claimed(claim) = table.websocket().lookup(WORKSPACE_OP) else {
        panic!("Native terminal family must claim workspace_op");
    };
    assert_eq!(claim.family, TERMINAL_FAMILY);
    claim
}

#[tokio::test]
async fn workspace_attach_and_snapshot_remain_unclaimed_in_production() {
    let context = fixture_context(Arc::new(RecordingWorkspaceOps::default()));
    let native = routes(RouteBackend::Native, Arc::clone(&context));
    let unbound = routes(
        RouteBackend::Native,
        Arc::new(FamilyContext::unconfigured()),
    );
    let proxy = routes(RouteBackend::Proxy, Arc::clone(&context));
    let compare = routes(RouteBackend::Compare, context);
    for table in [&native, &unbound, &proxy, &compare] {
        for kind in READ_TYPES {
            assert!(
                matches!(table.websocket().lookup(kind), ClaimMatch::Unclaimed),
                "{kind} still uses the Python bridge"
            );
        }
    }
    for table in [&unbound, &proxy, &compare] {
        assert!(matches!(
            table.websocket().lookup(WORKSPACE_OP),
            ClaimMatch::Unclaimed
        ));
    }
    workspace_claim(&native);
}

#[tokio::test]
async fn workspace_dotted_op_dispatch_matrix() {
    // R1 owns the two send rows. Output wait remains fixture-only pending matcher parity.
    let mutations = [
        ("workspace.create", json!({})),
        (
            "workspace.rename",
            json!({"workspace":"w", "name":"renamed"}),
        ),
        ("workspace.close", json!({"workspace":"w"})),
        (
            "workspace.set_focus_hints",
            json!({"workspace":"w", "project_id":null, "tab":null, "pane":null}),
        ),
        ("workspace.select", json!({"workspace":"w", "tab":"t"})),
        ("tab.create", json!({"workspace":"w", "project_id":"p"})),
        ("tab.rename", json!({"tab":"t", "title":null})),
        ("tab.move", json!({"tab":"t", "position":0})),
        ("tab.reorder", json!({"workspace":"w", "order":["t"]})),
        ("tab.close", json!({"tab":"t"})),
        ("tab.rebalance", json!({"tab":"t"})),
        ("pane.split", json!({"pane":"p", "axis":"horizontal"})),
        ("pane.swap", json!({"pane":"p", "other":"q"})),
        ("pane.move", json!({"pane":"p", "tab":"t"})),
        ("pane.resize", json!({"pane":"p", "ratio":0.5})),
        ("pane.rename", json!({"pane":"p", "label":null})),
        ("pane.close", json!({"pane":"p"})),
    ];
    let table = routes(
        RouteBackend::Native,
        fixture_context(Arc::new(RecordingWorkspaceOps::default())),
    );
    let schedule = workspace_claim(&table).claim.schedule;
    let WsSchedule::OffLoop { chain_key } = schedule(&workspace_op("workspace.list", json!({})))
    else {
        panic!("workspace.list must be cancellable off-loop work");
    };
    for (op, args) in mutations {
        assert!(
            matches!(schedule(&workspace_op(op, args)), WsSchedule::Durable { chain_key: candidate } if candidate == chain_key),
            "{op} must settle on the same connection chain as workspace.list"
        );
    }
    for frame in [
        workspace_op("pane.read", json!({"pane":"p"})),
        workspace_op("synthetic.op", json!({})),
        json!({"type": WORKSPACE_OP, "op": 7}),
        json!({"type": WORKSPACE_OP}),
    ] {
        assert!(
            matches!(schedule(&frame), WsSchedule::OffLoop { chain_key: candidate } if candidate == chain_key),
            "read or unrecognized request must be cancellable on the same chain: {frame}"
        );
    }
    let invalid = workspace_op("workspace.set_focus_hints", json!({"workspace":"w"}));
    assert!(
        matches!(schedule(&invalid), WsSchedule::Durable { chain_key: candidate } if candidate == chain_key),
        "a known mutation is durable even when validation rejects the request"
    );
}

fn workspace_op(op: &str, mut args: Value) -> Value {
    args["type"] = json!(WORKSPACE_OP);
    args["op"] = json!(op);
    args
}

#[tokio::test]
async fn workspace_op_preserves_recorded_wire_refusals() {
    let service = Arc::new(RecordingWorkspaceOps::default());
    let (mut bridge, authorization) = terminal_bridge(fixture_context(Arc::clone(&service))).await;
    let (mut public, mut leg) = bridge
        .open(&[("authorization", &authorization)], false, Some(WELCOME))
        .await;
    assert_eq!(public.text("bridged welcome").await, WELCOME);

    for source in [
        include_str!("../../../tests/contracts/terminal_ws_gaps/workspace_op_unknown_op.json"),
        include_str!("../../../tests/contracts/terminal_ws_gaps/workspace_op_missing_field.json"),
        include_str!("../../../tests/contracts/terminal_ws_gaps/workspace_op_field_type.json"),
        include_str!("../../../tests/contracts/terminal_ws_gaps/workspace_op_unknown_field.json"),
        include_str!("../../../tests/contracts/terminal_ws_gaps/workspace_op_not_configured.json"),
    ] {
        let case: Value = serde_json::from_str(source).expect("recorded WS workspace refusal");
        let request = &case["frames"][0];
        let expected: Value =
            serde_json::from_str(case["replies"][0][0].as_str().unwrap()).unwrap();
        public.send(Message::text(request.to_string())).await;
        let response = tokio::select! {
            response = public.text("native workspace refusal") => response,
            forwarded = leg.next("unexpected Python workspace operation") => {
                panic!("{} forwarded to the Python bridge: {forwarded:?}", case["name"]);
            }
        };
        let actual: Value = serde_json::from_str(&response).expect("workspace refusal JSON");
        assert_eq!(actual, expected, "{}", case["name"]);
    }

    for (op, args, reason) in [
        (
            "workspace.set_focus_hints",
            json!({"workspace":"w", "tab":null, "pane":null}),
            "Missing field: project_id",
        ),
        (
            "pane.read",
            json!({"pane":"p", "lines":true}),
            "Field lines must be int",
        ),
        (
            "tab.create",
            json!({"workspace":"w", "project_id":"p", "terminal_theme":"invalid"}),
            "Field terminal_theme must be dict or null",
        ),
    ] {
        let mut request = workspace_op(op, args);
        request["request_id"] = json!("invalid-fields");
        public.send(Message::text(request.to_string())).await;
        let reply: Value =
            serde_json::from_str(&public.text("workspace invalid fields").await).unwrap();
        assert_eq!(
            reply,
            json!({"type":"workspace_error", "request_id":"invalid-fields", "code":"invalid_op", "reason":reason})
        );
    }

    let list =
        json!({"type": WORKSPACE_OP, "op": "workspace.list", "request_id": "list", "node": null});
    public.send(Message::text(list.to_string())).await;
    let reply: Value = serde_json::from_str(&public.text("workspace list result").await).unwrap();
    assert_eq!(
        reply,
        json!({"type": WORKSPACE_OP, "op": "workspace.list", "request_id": "list", "result": []})
    );
    let calls = service.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].name, "pane.split");
    assert_eq!(
        Value::Object(calls[0].arguments.clone()),
        json!({"pane": "p", "axis": "horizontal"})
    );
    assert_eq!(calls[1].name, "workspace.list");
    assert_eq!(
        Value::Object(calls[1].arguments.clone()),
        json!({"node": null})
    );
}

#[tokio::test]
async fn workspace_attach_and_snapshot_reach_the_existing_bridge() {
    let (mut bridge, authorization) =
        terminal_bridge(Arc::new(FamilyContext::unconfigured())).await;
    let (mut public, mut leg) = bridge
        .open(&[("authorization", &authorization)], false, Some(WELCOME))
        .await;
    assert_eq!(public.text("bridged welcome").await, WELCOME);
    for kind in READ_TYPES {
        let request =
            Message::text(json!({"type":kind,"request_id":kind,"workspace":"w"}).to_string());
        public.send(request.clone()).await;
        assert_eq!(leg.next("workspace read stays proxied").await, request);
    }
    let request = Message::text(workspace_op("workspace.list", json!({})).to_string());
    public.send(request.clone()).await;
    assert_eq!(leg.next("workspace service is unbound").await, request);
}

const WORKSPACES: &str = "gobby-workspaces";
const FORBIDDEN: &str = "Workspace tools act only for a session or the operator's local token";
const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const PROJECT: &str = "00000000-0000-4000-8000-000000000002";
const USER: &str = "00000000-0000-4000-8000-000000000003";

struct McpRow {
    name: &'static str,
    required: Value,
    defaults: Value,
    read_only: bool,
    held: bool,
}

fn mcp_rows() -> Vec<McpRow> {
    [
        ("list_nodes", json!({}), json!({}), true, false),
        ("list_workspaces", json!({}), json!({}), true, false),
        (
            "get_workspace",
            json!({"workspace":"w"}),
            json!({}),
            true,
            false,
        ),
        (
            "create_workspace",
            json!({}),
            json!({"name":"default"}),
            false,
            false,
        ),
        (
            "close_workspace",
            json!({"workspace":"w"}),
            json!({}),
            false,
            false,
        ),
        (
            "create_tab",
            json!({"workspace":"w","project_id":"p"}),
            json!({"worktree_id":null,"title":null,"terminal_id":null}),
            false,
            false,
        ),
        ("close_tab", json!({"tab":"t"}), json!({}), false, false),
        (
            "move_tab",
            json!({"tab":"t","position":0}),
            json!({"workspace":null}),
            false,
            false,
        ),
        (
            "split_pane",
            json!({"pane":"p","axis":"horizontal"}),
            json!({"terminal_id":null}),
            false,
            false,
        ),
        ("close_pane", json!({"pane":"p"}), json!({}), false, false),
        (
            "move_pane",
            json!({"pane":"p","tab":"t"}),
            json!({"beside":null,"axis":"horizontal"}),
            false,
            false,
        ),
        (
            "swap_panes",
            json!({"pane":"p","other":"q"}),
            json!({}),
            false,
            false,
        ),
        (
            "rebalance_tab",
            json!({"tab":"t","rows":24}),
            json!({"columns":80,"layout":"balanced","workspace":null,"seats":null}),
            false,
            false,
        ),
        (
            "rename_workspace_item",
            json!({"ref":"w"}),
            json!({"name":null}),
            false,
            false,
        ),
        (
            "send_text",
            json!({"pane":"p","text":"fixture"}),
            json!({"submit":false,"idempotency_key":null}),
            false,
            true,
        ),
        (
            "send_pane_keys",
            json!({"pane":"p","keys":"enter"}),
            json!({"literal":true,"idempotency_key":null}),
            false,
            true,
        ),
        (
            "read_pane",
            json!({"pane":"p"}),
            json!({"lines":50}),
            true,
            false,
        ),
        (
            "wait_for_pane_output",
            json!({"pane":"p","pattern":"ready"}),
            json!({"timeout_seconds":300.0,"poll_interval_seconds":2.0}),
            false,
            true,
        ),
    ]
    .into_iter()
    .map(|(name, required, mut defaults, read_only, held)| {
        defaults["node"] = Value::Null;
        McpRow {
            name,
            required,
            defaults,
            read_only,
            held,
        }
    })
    .collect()
}

#[derive(Default)]
struct SharedMcpOperations {
    calls: Mutex<Vec<&'static str>>,
    arguments: Mutex<Vec<serde_json::Map<String, Value>>>,
    scopes: Mutex<Vec<(String, ToolCaller, bool)>>,
}

impl WorkspaceOpService for SharedMcpOperations {
    fn execute<'a>(
        &'a self,
        _caller: &'a Caller,
        operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            let mut calls = self.calls.lock().unwrap();
            calls.push(operation.name);
            Ok(json!({"call_count":calls.len()}))
        })
    }

    fn execute_mcp<'a>(
        &'a self,
        scope: &'a WorkspaceMcpScope,
        operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async move {
            let actor = match &scope.actor {
                WorkspaceMcpActor::Session(id) => format!("session:{id}"),
                WorkspaceMcpActor::Operator => "operator".to_owned(),
            };
            self.scopes
                .lock()
                .unwrap()
                .push((actor, scope.caller.clone(), scope.sweep_dead_panes));
            let mut calls = self.calls.lock().unwrap();
            self.arguments
                .lock()
                .unwrap()
                .push(operation.arguments.clone());
            calls.push(operation.name);
            if operation.arguments.get("node") == Some(&json!("missing")) {
                return Err(WorkspaceOpError {
                    code: "not_found",
                    reason: "Fixture node not found".into(),
                });
            }
            Ok(json!({"call_count":calls.len()}))
        })
    }
}

fn mcp_registry(ops: Option<Arc<WorkspaceOps>>) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(WorkspaceMcp::new(ops))]).expect("workspace MCP registry")
}

fn mcp_context(caller: Option<ToolCaller>, session_id: Option<&str>) -> ToolContext {
    ToolContext {
        caller,
        session_id: session_id.map(str::to_owned),
        // Context project and run are dispatch metadata, never the verified caller.
        project_id: Some("dispatch-project".into()),
        agent_run_id: Some("dispatch-run".into()),
        ..ToolContext::default()
    }
}

fn session_caller() -> ToolCaller {
    ToolCaller::Session {
        session_id: SESSION.into(),
        user_id: Some(USER.into()),
        project_id: PROJECT.into(),
    }
}

fn agent_caller() -> ToolCaller {
    ToolCaller::Agent {
        session_id: SESSION.into(),
        user_id: Some(USER.into()),
        project_id: PROJECT.into(),
        agent_run_id: Some("verified-run".into()),
    }
}

#[tokio::test]
async fn workspace_mcp_discovery_and_call_match_all_rows() {
    let service = Arc::new(SharedMcpOperations::default());
    let registry = mcp_registry(Some(Arc::new(WorkspaceOps::new(service.clone()))));
    let rows = mcp_rows();
    assert_eq!(
        registry
            .tools(WORKSPACES)
            .map(|tool| tool.name())
            .collect::<Vec<_>>(),
        rows.iter().map(|row| row.name).collect::<Vec<_>>(),
        "recorded tools and discovery order"
    );
    let mut expected_calls = 0;
    for row in &rows {
        let tool = registry.tool(WORKSPACES, row.name).unwrap();
        assert_eq!(
            tool.read_only(),
            row.read_only,
            "{} read-only classification",
            row.name
        );
        let mut schema = tool.input_schema().clone();
        let required = schema["required"].as_array_mut().expect("required array");
        required.sort_unstable_by(|left, right| left.as_str().cmp(&right.as_str()));
        assert_eq!(
            schema,
            recorded_input_schema(row),
            "{} input schema",
            row.name
        );
        if row.held {
            continue;
        }
        let context = mcp_context(Some(session_caller()), Some(SESSION));
        let actual = registry
            .call(WORKSPACES, row.name, context.clone(), row.required.clone())
            .await
            .unwrap();
        expected_calls += 1;
        assert_eq!(
            actual,
            json!({"success":true,"call_count":expected_calls}),
            "{} wraps success",
            row.name
        );
        let mut expected_arguments = row.required.as_object().unwrap().clone();
        expected_arguments.extend(
            row.defaults
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, default)| !default.is_null())
                .map(|(name, default)| (name.clone(), default.clone())),
        );
        assert_eq!(
            service.arguments.lock().unwrap().last(),
            Some(&expected_arguments),
            "{} service arguments",
            row.name
        );
        let mut missing = row.required.clone();
        missing["node"] = json!("missing");
        let actual = registry
            .call(WORKSPACES, row.name, context, missing)
            .await
            .unwrap();
        expected_calls += 1;
        assert_eq!(
            actual,
            json!({"success":false,"code":"not_found","error":"Fixture node not found"}),
            "{} wraps service refusal",
            row.name
        );
    }
    let context = mcp_context(Some(session_caller()), Some(SESSION));
    let invalid = registry
        .call(
            WORKSPACES,
            "rebalance_tab",
            context.clone(),
            json!({"tab":"t","rows":24,"seats":[{"name":"fixture","pane":false}]}),
        )
        .await
        .unwrap();
    assert_eq!(
        invalid,
        json!({"success":false,"code":"invalid_ref","error":"Seat 'fixture' needs a pane ref or null"})
    );
    let injected = registry
        .call(
            WORKSPACES,
            "list_workspaces",
            context.clone(),
            json!({"actor":"operator"}),
        )
        .await
        .unwrap();
    assert_eq!(injected["success"], false);
    assert_eq!(injected["code"], "invalid_op");
    assert_eq!(service.calls.lock().unwrap().len(), expected_calls);
    let valid = registry.call(WORKSPACES, "rebalance_tab", context, json!({"tab":"t","rows":24,"seats":[{"name":"left","pane":"p"},{"name":"unplaced","pane":null}]})).await.unwrap();
    expected_calls += 1;
    assert_eq!(
        valid,
        json!({"success":true,"call_count":expected_calls,"tiled":["left"],"skipped":[{"seat":"unplaced","reason":"pane_missing"}]})
    );
    assert_eq!(
        service
            .arguments
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .get("seats"),
        None
    );
}

#[tokio::test]
async fn workspace_mcp_principal_matrix_fails_closed() {
    let service = Arc::new(SharedMcpOperations::default());
    let registry = mcp_registry(Some(Arc::new(WorkspaceOps::new(service.clone()))));
    let denied = json!({"success":false,"code":"forbidden","error":FORBIDDEN});
    let cases = [
        (None, Some(SESSION), None, false),
        (Some(session_caller()), None, None, false),
        (Some(session_caller()), Some("other"), None, false),
        (Some(agent_caller()), None, None, false),
        (Some(agent_caller()), Some("other"), None, false),
        (Some(agent_caller()), Some(SESSION), Some(SESSION), true),
        (Some(session_caller()), Some(SESSION), Some(SESSION), false),
        (
            Some(ToolCaller::ApiKey {
                user_id: USER.into(),
            }),
            None,
            Some("operator"),
            false,
        ),
        (
            Some(ToolCaller::ApiKey {
                user_id: USER.into(),
            }),
            Some(SESSION),
            Some(SESSION),
            false,
        ),
        (
            Some(ToolCaller::Browser {
                user_id: USER.into(),
            }),
            None,
            Some("operator"),
            false,
        ),
        (
            Some(ToolCaller::Browser {
                user_id: USER.into(),
            }),
            Some(SESSION),
            Some(SESSION),
            false,
        ),
        (
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            }),
            None,
            Some("operator"),
            false,
        ),
        (
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(Some(USER.into())),
            }),
            Some(SESSION),
            Some(SESSION),
            false,
        ),
        (
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(None),
            }),
            None,
            Some("operator"),
            false,
        ),
    ];
    let mut admitted = 0;
    for row in mcp_rows().into_iter().filter(|row| !row.held) {
        let inventory = matches!(row.name, "list_nodes" | "list_workspaces" | "get_workspace");
        for (caller, session, actor, managed) in &cases {
            let context = mcp_context(caller.clone(), *session);
            let actual = registry
                .call(WORKSPACES, row.name, context, row.required.clone())
                .await
                .unwrap();
            if let Some(actor) = actor.filter(|_| !managed || inventory) {
                admitted += 1;
                assert_eq!(
                    actual,
                    json!({"success":true,"call_count":admitted}),
                    "{} {caller:?} {session:?}",
                    row.name
                );
                let expected_actor = if actor == "operator" {
                    actor.to_owned()
                } else {
                    format!("session:{actor}")
                };
                assert_eq!(
                    service.scopes.lock().unwrap().last(),
                    Some(&(
                        expected_actor,
                        caller.clone().unwrap(),
                        !matches!(
                            caller,
                            Some(ToolCaller::Session { .. } | ToolCaller::Agent { .. })
                        )
                    )),
                    "{} service scope",
                    row.name
                );
            } else {
                assert_eq!(actual, denied, "{} {caller:?} {session:?}", row.name);
                assert_eq!(
                    service.scopes.lock().unwrap().len(),
                    admitted,
                    "denial reached service"
                );
            }
        }
    }
}

#[tokio::test]
async fn workspace_mcp_and_ws_share_one_bag_service() {
    let service = Arc::new(SharedMcpOperations::default());
    let mut extensions = Extensions::new();
    extensions.insert(WorkspaceOps::new(service.clone()));
    let context =
        Arc::new(ContextHandles::new(None, ConfigEpoch::unpublished()).context(extensions));
    let registry = ToolRegistry::new(vec![Box::new(WorkspaceMcp::from_context(&context))])
        .expect("compose MCP workspace tools from the WebSocket context");
    let operator = mcp_context(
        Some(ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        None,
    );
    let unbound = mcp_registry(None)
        .call(WORKSPACES, "list_workspaces", operator.clone(), json!({}))
        .await
        .unwrap();
    assert_eq!(
        unbound,
        json!({"success":false,"code":"terminal_failed","error":"Workspace ops are not configured"})
    );
    assert!(service.calls.lock().unwrap().is_empty());
    let mcp = registry
        .call(WORKSPACES, "list_workspaces", operator, json!({}))
        .await
        .unwrap();
    assert_eq!(mcp, json!({"success":true,"call_count":1}));

    let (mut bridge, authorization) = terminal_bridge(context).await;
    let (mut public, mut leg) = bridge
        .open(&[("authorization", &authorization)], false, Some(WELCOME))
        .await;
    assert_eq!(public.text("bridged welcome").await, WELCOME);
    let mut request = workspace_op("workspace.list", json!({}));
    request["request_id"] = json!("shared-service");
    public.send(Message::text(request.to_string())).await;
    let reply = tokio::select! {
        reply = public.text("shared service reply") => reply,
        forwarded = leg.next("unexpected Python workspace operation") => panic!("workspace request reached Python: {forwarded:?}"),
    };
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap(),
        json!({"type":WORKSPACE_OP,"op":"workspace.list","request_id":"shared-service","result":{"call_count":2}})
    );
    assert_eq!(
        *service.calls.lock().unwrap(),
        ["list_workspaces", "workspace.list"]
    );
}

struct LiveFixtureSession;

impl CapabilityLiveness for LiveFixtureSession {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

#[tokio::test]
async fn workspace_mcp_confined_cookie_denied_at_door() {
    let cookies = Arc::new(BrowserTestingRegistry::new());
    let token = cookies.mint(
        USER,
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: SESSION.into(),
            project_id: PROJECT.into(),
            machine_id: "00000000-0000-4000-8000-000000000004".into(),
            agent_run_id: Some("00000000-0000-4000-8000-000000000005".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    let state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(AuthState::new("workspace-fixture".into(), None, Default::default()).unwrap()),
    )
    .with_browser_testing(
        BrowserTestingOwner::Native,
        cookies,
        Arc::new(LiveFixtureSession),
    );
    let families = GatewayMount::Native.families(FAMILIES);
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, routes);
    let request = Request::post("/api/mcp/tools/call")
        .header("host", "127.0.0.1")
        .header("cookie", format!("gobby_session={token}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"server_name":WORKSPACES,"tool_name":"list_workspaces","arguments":{}})
                .to_string(),
        ))
        .unwrap();
    let response = door
        .handle(request, ([127, 0, 0, 1], 50_000).into(), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 16_384).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("browser_authority_refused"),
        "confined request must stop at browser admission"
    );
}

// The Python registry publishes scalar Optional types and omits a None default.
fn recorded_input_schema(row: &McpRow) -> Value {
    let required = row.required.as_object().unwrap();
    let defaults = row.defaults.as_object().unwrap();
    let mut properties = serde_json::Map::new();
    for (name, sample) in required.iter().chain(defaults) {
        let kind = match name.as_str() {
            "seats" => "array",
            "position" | "rows" | "columns" | "lines" => "integer",
            "submit" | "literal" => "boolean",
            "timeout_seconds" | "poll_interval_seconds" => "number",
            _ => "string",
        };
        let mut property = json!({"type":kind});
        match name.as_str() {
            "axis" => property["enum"] = json!(["horizontal", "vertical"]),
            "layout" => property["enum"] = json!(["balanced", "tiled"]),
            _ => (),
        }
        if defaults.contains_key(name) && !sample.is_null() {
            property["default"] = sample.clone();
        }
        properties.insert(name.clone(), property);
    }
    let mut required = required.keys().collect::<Vec<_>>();
    required.sort_unstable();
    json!({"type":"object","properties":properties,"required":required})
}

#[path = "workspace_family/read_ws.rs"]
mod read_ws;
