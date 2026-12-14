//! Tests against the terminal family's registry and isolated public WS bridge.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use gobby_core::admission::Caller;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::WsSchedule;
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::websocket::registry::{ClaimMatch, RegisteredClaim};
use gobby_terminals::{WorkspaceOpError, WorkspaceOpService, WorkspaceOperation, WorkspaceOps};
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
