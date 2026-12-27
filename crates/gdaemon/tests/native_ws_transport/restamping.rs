use super::{
    AnyKey, AuthState, BTreeMap, BackendState, DIRECT, FAMILIES, FrontDoor, FrontDoorState,
    Harness, LOOPBACK, Leg, Message, PUBLISH, RouteTable, SECRET, StatusCode, api_key_format,
    private_request, ready_frame, serve_front_door, settings, stub_bridge, subscribe_op, within,
};
use crate::terminal_family_inventory::publish_inventory_state;
use gobby_client::app::Workspace;
use gobby_client::daemon::{Daemon, DaemonEvent, LiveDaemon, WorkspaceEvent, WorkspaceSnapshot};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::websocket::broker::BroadcastBrokerPublisher;
use gobby_daemon::websocket::registry::ClaimMatch;
use gobby_terminals::ws::{TerminalHandle, TerminalLease};
use gobby_terminals::ws_protocol::{
    TERMINAL_LIST_MAX_ENCODED_BYTES, TERMINAL_WS_FRAGMENT_MAX_WRAPPED_BYTES, fragment_event,
};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const FAMILY: &str = "terminal_ws";
const PYTHON_EPOCH: &str = "00000000-0000-4000-8000-000000000000";
const PYTHON_SEQ: u64 = 41;
const TERMINAL: Uuid = Uuid::from_u128(12);
const WORKSPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const MARKER: &str = r#"{ "type" : "agent_event", "event" : "publish finished" }"#;

fn publication(filter: &Value, frame: String) -> Value {
    json!({"op": "publish", "filter": filter, "frames": [frame]})
}

struct Fixture {
    harness: Harness,
    door: FrontDoor,
    client: LiveDaemon,
    leg: Leg,
    lease: Option<Arc<TerminalLease>>,
}

async fn connect(mode: RouteBackend) -> Fixture {
    let (backend, legs) = stub_bridge().await;
    let mut harness = Harness::serve(backend, legs).await;
    let generation = harness
        .bind_settings(settings(
            TERMINAL_WS_FRAGMENT_MAX_WRAPPED_BYTES as u64,
            30,
            10,
        ))
        .await;
    let key = api_key_format::encode(&[7; 32]);
    let mut state = if mode == RouteBackend::Native {
        publish_inventory_state(backend, &key)
    } else {
        let auth = AuthState::new(
            "fixture-bootstrap".into(),
            Some(Arc::new(AnyKey)),
            Default::default(),
        )
        .expect("fixture auth");
        FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
    };
    let lease = state
        .context
        .extension::<TerminalHandle>()
        .and_then(|handle| handle.current());
    state.native_ws = harness.native.clone();
    state.ws_listener = true;
    let table = RouteTable::new(FAMILIES, &BTreeMap::from([(FAMILY.into(), mode)]), &state);
    assert_eq!(
        matches!(table.websocket().lookup("terminal_list"), ClaimMatch::Claimed(claim) if claim.family == FAMILY),
        lease.is_some(),
    );
    let door = FrontDoor::new(state, table);
    let address = serve_front_door(door.clone()).await;
    let client =
        tokio::spawn(async move { LiveDaemon::connect(format!("http://{address}"), key).await });
    let mut leg = harness.next_leg().await;
    leg.send(Message::text(ready_frame(&generation))).await;
    leg.send(Message::text(r#"{"type":"connection_established"}"#))
        .await;
    let client = within("gclient subscribes through the listener", client)
        .await
        .expect("gclient task")
        .expect("gclient connection and subscription acknowledgement");
    Fixture {
        harness,
        door,
        client,
        leg,
        lease,
    }
}

async fn publish(harness: &Harness, door: &FrontDoor, ops: Value) {
    let body = json!({"generation": harness.generation, "ops": ops}).to_string();
    let request = private_request(PUBLISH, Some(SECRET), Some(&harness.token), body);
    let peer = LOOPBACK.parse().expect("fixture worker peer");
    // Keep FrontDoor's routing future out of the caller's fixture state.
    let response = within(
        "private publish",
        Box::pin(door.handle(request, peer, false)),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "private publish ingress"
    );
}

async fn attach_workspace(
    harness: &Harness,
    door: &FrontDoor,
    client: &LiveDaemon,
    leg: &mut Leg,
    stamp: &Value,
) -> WorkspaceSnapshot {
    let attach = client.attach_workspace(None, Some(WORKSPACE), None);
    // The Python bridge still serves this read in the fixture. The real client
    // must observe both the scoped subscription and the correlated snapshot.
    let answer = async {
        let request = leg.next("workspace attach forwarded to worker").await;
        let request: Value = serde_json::from_str(request.to_text().expect("text request"))
            .expect("workspace attach request");
        assert_eq!(request["type"], "workspace_attach");
        let selector = format!("workspace_event:workspace_id={WORKSPACE}");
        publish(harness, door, json!([subscribe_op(leg.id(), &[&selector])])).await;
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/terminal_ws_golden/workspace_snapshot.json"
        ))
        .expect("workspace snapshot fixture");
        snapshot["request_id"] = request["request_id"].clone();
        snapshot["snapshot"] = stamp.clone();
        leg.send(Message::text(snapshot.to_string())).await;
    };
    let (result, ()) = within("gclient receives the attached-workspace snapshot", async {
        tokio::join!(attach, answer)
    })
    .await;
    result.expect("workspace attach reply")
}

fn workspace_publications() -> (WorkspaceEvent, Vec<Value>) {
    let mut wire: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
    ))
    .expect("workspace event fixture");
    wire["daemon_epoch"] = json!(PYTHON_EPOCH);
    wire["seq"] = json!(PYTHON_SEQ + 1);
    let pane = wire["panes"][0].clone();
    wire["panes"] = Value::Array(
        (1..=12_000)
            .map(|index| {
                let mut row = pane.clone();
                row["id"] = json!(Uuid::from_u128(index));
                row["ref"] = json!(index);
                row
            })
            .collect(),
    );
    let raw = wire.to_string();
    assert!(raw.len() > TERMINAL_LIST_MAX_ENCODED_BYTES);
    let filter = json!({"type": "workspace_event", "workspace_id": WORKSPACE});
    let ops: Vec<_> = fragment_event(
        "workspace_event",
        WORKSPACE,
        WORKSPACE,
        PYTHON_SEQ + 1,
        raw.as_bytes(),
    )
    .expect("split oversized workspace event")
    .into_iter()
    .map(|frame| publication(&filter, frame.to_string()))
    .collect();
    assert!(ops.len() >= 3, "needs separate operations and requests");
    (
        serde_json::from_value(wire).expect("typed workspace event fixture"),
        ops,
    )
}

struct Observation {
    model: Workspace<LiveDaemon>,
    inventory: Value,
    lifecycle: Vec<(String, u64)>,
    workspace: WorkspaceEvent,
}

async fn observe(mode: RouteBackend) -> Observation {
    let Fixture {
        mut harness,
        door,
        client,
        mut leg,
        lease,
    } = connect(mode).await;
    let terminal = json!({
        "type": "terminal_event", "event": "created", "terminal_id": TERMINAL,
        "timestamp": "2026-01-01T00:00:00+00:00", "daemon_epoch": PYTHON_EPOCH, "seq": PYTHON_SEQ,
    });
    let (inventory, mut observer) = if let Some(lease) = &lease {
        let listing = within(
            "live gclient reads the served native inventory",
            client.send(json!({"type": "terminal_list", "request_id": "native-inventory"})),
        )
        .await
        .expect("terminal inventory reply");
        let stamp = listing["snapshot"].clone();
        assert_eq!(stamp, lease.inventory_snapshot());
        let (mut wire, wire_leg) = harness.admit(DIRECT, &[]).await;
        wire.send(Message::text(
            r#"{"type":"subscribe","events":["agent_event"]}"#,
        ))
        .await;
        let _ack = wire
            .text("wire observer subscription acknowledgement")
            .await;
        (stamp, Some((wire, wire_leg)))
    } else {
        (json!({"daemon_epoch": PYTHON_EPOCH, "seq": 0}), None)
    };
    let snapshot = attach_workspace(&harness, &door, &client, &mut leg, &inventory).await;
    let mut model = Workspace::live(client.clone());
    model.apply_workspace_snapshot(snapshot);
    let (_, mut events) = client.subscribe();

    if let Some(lease) = &lease {
        lease.publish_event(
            &BroadcastBrokerPublisher::new(harness.broker.clone()),
            "killed",
            TERMINAL,
            None,
        );
    }
    publish(&harness, &door, json!([super::publish_op(&terminal)])).await;
    let (mut expected_workspace, ops) = workspace_publications();
    publish(&harness, &door, Value::Array(ops[..2].to_vec())).await;
    for op in ops.into_iter().skip(2) {
        publish(&harness, &door, json!([op])).await;
    }
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &harness,
        &door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    if let Some((wire, _wire_leg)) = &mut observer {
        assert_eq!(wire.text("unrelated event bytes").await, MARKER);
    }

    let (lifecycle, workspace) = within("delivered events before the publish marker", async {
        let mut lifecycle = Vec::new();
        let mut workspace = Vec::new();
        loop {
            match events.recv().await.expect("subscribed gclient event") {
                DaemonEvent::Terminal {
                    daemon_epoch,
                    seq,
                    payload,
                } => {
                    assert_eq!(payload["terminal_id"], terminal["terminal_id"]);
                    let event = if lease.is_some() && lifecycle.is_empty() {
                        "killed"
                    } else {
                        "created"
                    };
                    assert_eq!(payload["event"], event);
                    lifecycle.push((daemon_epoch, seq));
                }
                DaemonEvent::Workspace(event) => {
                    assert_eq!(lifecycle.len(), if lease.is_some() { 2 } else { 1 });
                    workspace.push(*event);
                }
                DaemonEvent::Message(message) if message == marker => break,
                other => panic!("unexpected gclient event before marker: {other:?}"),
            }
        }
        assert_eq!(lifecycle.len(), if lease.is_some() { 2 } else { 1 });
        assert_eq!(workspace.len(), 1, "one fully reassembled workspace event");
        (lifecycle, workspace.pop().expect("one workspace event"))
    })
    .await;
    expected_workspace
        .daemon_epoch
        .clone_from(&workspace.daemon_epoch);
    expected_workspace.seq = workspace.seq;
    assert!(
        workspace == expected_workspace,
        "reassembled workspace payload differs"
    );
    Observation {
        model,
        inventory,
        lifecycle,
        workspace,
    }
}

#[tokio::test]
async fn private_publish_restamps_terminal_and_fragmented_workspace_events_for_gclient() {
    let proxy = observe(RouteBackend::Proxy).await;
    assert_eq!(proxy.lifecycle, [(PYTHON_EPOCH.to_owned(), PYTHON_SEQ)]);
    assert_eq!(proxy.workspace.daemon_epoch, PYTHON_EPOCH);
    assert_eq!(proxy.workspace.seq, PYTHON_SEQ + 1);

    let mut native = observe(RouteBackend::Native).await;
    let epoch = native.inventory["daemon_epoch"]
        .as_str()
        .expect("native inventory epoch");
    let [(native_epoch, native_seq), (terminal_epoch, terminal_seq)] = &native.lifecycle[..] else {
        panic!("expected native lifecycle and Python terminal events");
    };
    assert_eq!(
        native_epoch, epoch,
        "native lifecycle uses the served lease epoch"
    );
    assert_eq!(
        terminal_epoch, epoch,
        "delivered Python terminal_event must use the served native epoch"
    );
    assert_eq!(
        native.workspace.daemon_epoch, epoch,
        "delivered Python workspace_event must use the served native epoch"
    );
    assert!(
        *native_seq < *terminal_seq && *terminal_seq < native.workspace.seq,
        "event sequences must rise across the native and Python producers"
    );
    assert!(
        native.model.apply_workspace_event(&native.workspace),
        "gclient must accept the reassembled workspace event against its pinned snapshot"
    );
}
