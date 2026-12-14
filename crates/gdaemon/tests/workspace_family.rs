//! Tests against the terminal family's registry and isolated public WS bridge.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::WsSchedule;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::websocket::registry::{ClaimMatch, RegisteredClaim};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::terminal_family_ws::terminal_bridge;

const TERMINAL_FAMILY: &str = "terminal_ws";
const WORKSPACE_OP: &str = "workspace_op";
const READ_TYPES: [&str; 2] = ["workspace_attach", "workspace_snapshot"];
const WELCOME: &str = r#"{"type":"welcome"}"#;

fn routes(backend: RouteBackend) -> RouteTable {
    let state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(
            AuthState::new("workspace-fixture".into(), None, Default::default())
                .expect("fixture auth"),
        ),
    );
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
    let native = routes(RouteBackend::Native);
    let proxy = routes(RouteBackend::Proxy);
    let compare = routes(RouteBackend::Compare);
    for table in [&native, &proxy, &compare] {
        for kind in READ_TYPES {
            assert!(
                matches!(table.websocket().lookup(kind), ClaimMatch::Unclaimed),
                "{kind} still uses the Python bridge"
            );
        }
    }
    for table in [&proxy, &compare] {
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
    let table = routes(RouteBackend::Native);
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
    let (mut bridge, authorization) =
        terminal_bridge(Arc::new(FamilyContext::unconfigured())).await;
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
}
