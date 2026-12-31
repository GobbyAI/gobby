use super::{
    AnyKey, AuthState, BTreeMap, BackendState, DIRECT, FAMILIES, FrontDoor, FrontDoorState,
    Harness, LOOPBACK, Leg, Message, PUBLISH, RouteTable, SECRET, Site, StatusCode, StreamExt,
    api_key_format, private_request, ready_frame, serve_front_door, settings, stub_bridge,
    subscribe_op, within,
};
use crate::terminal_family_inventory::publish_inventory_state;
use gobby_client::app::Workspace;
use gobby_client::daemon::{Daemon, DaemonEvent, LiveDaemon, WorkspaceEvent, WorkspaceSnapshot};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::routes::terminal_route_latch;
use gobby_daemon::websocket::broker::BroadcastBrokerPublisher;
use gobby_daemon::websocket::registry::ClaimMatch;
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::ws::{TerminalHandle, TerminalLease};
use gobby_terminals::ws_protocol::{
    TERMINAL_LIST_MAX_ENCODED_BYTES, TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES,
    TERMINAL_WS_FRAGMENT_MAX_WRAPPED_BYTES, TERMINAL_WS_FRAGMENT_REASSEMBLY_TIMEOUT,
    fragment_event,
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const FAMILY: &str = "terminal_ws";
const PYTHON_EPOCH: &str = "00000000-0000-4000-8000-000000000000";
const PYTHON_SEQ: u64 = 41;
const TERMINAL: Uuid = Uuid::from_u128(12);
const WORKSPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const MARKER: &str = r#"{ "type" : "agent_event", "event" : "publish finished" }"#;

fn publication(filter: &Value, frame: String) -> Value {
    json!({"op": "publish", "filter": filter, "frames": [frame]})
}

fn python_terminal_event() -> Value {
    json!({
        "type": "terminal_event", "event": "created", "terminal_id": TERMINAL,
        "timestamp": "2026-01-01T00:00:00+00:00", "daemon_epoch": PYTHON_EPOCH, "seq": PYTHON_SEQ,
    })
}

struct Fixture {
    harness: Harness,
    door: FrontDoor,
    address: SocketAddr,
    backend: SocketAddr,
    client: LiveDaemon,
    leg: Leg,
    lease: Option<Arc<TerminalLease>>,
    handle: Option<Arc<TerminalHandle>>,
}

fn key() -> String {
    api_key_format::encode(&[7; 32])
}

async fn welcome(harness: &mut Harness) -> Leg {
    let mut leg = harness.next_leg().await;
    leg.send(Message::text(ready_frame(&harness.generation)))
        .await;
    leg.send(Message::text(r#"{"type":"connection_established"}"#))
        .await;
    leg
}

async fn live_client(harness: &mut Harness, address: SocketAddr) -> (LiveDaemon, Leg) {
    let client =
        tokio::spawn(async move { LiveDaemon::connect(format!("http://{address}"), key()).await });
    let leg = welcome(harness).await;
    let client = within("gclient subscribes through the listener", client)
        .await
        .expect("gclient task")
        .expect("gclient connection and subscription acknowledgement");
    (client, leg)
}

async fn connect(mode: RouteBackend) -> Fixture {
    let (backend, legs) = stub_bridge().await;
    let mut harness = Harness::serve(backend, legs).await;
    harness
        .bind_settings(settings(
            TERMINAL_WS_FRAGMENT_MAX_WRAPPED_BYTES as u64,
            30,
            10,
        ))
        .await;
    let mut state = if mode == RouteBackend::Native {
        publish_inventory_state(backend, &key())
    } else {
        let auth = AuthState::new(
            "fixture-bootstrap".into(),
            Some(Arc::new(AnyKey)),
            Default::default(),
        )
        .expect("fixture auth");
        FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
    };
    let handle = state.context.extension::<TerminalHandle>();
    let lease = handle.as_ref().and_then(|handle| handle.current());
    state.native_ws = harness.native.clone();
    state.ws_listener = true;
    // An explicit Native row would also move the terminal host out of Python.
    let routes = if mode == RouteBackend::Native {
        BTreeMap::new()
    } else {
        BTreeMap::from([(FAMILY.into(), mode)])
    };
    assert_eq!(
        terminal_route_latch(&routes)
            .expect("terminal route")
            .mode(),
        SupervisorMode::Observer,
        "Python must own the terminal host",
    );
    let table = RouteTable::new(FAMILIES, &routes, &state);
    assert_eq!(
        matches!(table.websocket().lookup("terminal_list"), ClaimMatch::Claimed(claim) if claim.family == FAMILY),
        lease.is_some(),
    );
    let door = FrontDoor::new(state, table);
    let address = serve_front_door(door.clone()).await;
    let (client, leg) = live_client(&mut harness, address).await;
    Fixture {
        harness,
        door,
        address,
        backend,
        client,
        leg,
        lease,
        handle,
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
    let selector = format!("workspace_event:workspace_id={WORKSPACE}");
    attach_workspace_selected(harness, door, client, leg, stamp, &selector).await
}

async fn attach_workspace_selected(
    harness: &Harness,
    door: &FrontDoor,
    client: &LiveDaemon,
    leg: &mut Leg,
    stamp: &Value,
    selector: &str,
) -> WorkspaceSnapshot {
    let attach = client.attach_workspace(None, Some(WORKSPACE), None);
    // The Python bridge still serves this read in the fixture. The real client
    // must observe both the scoped subscription and the correlated snapshot.
    let answer = async {
        let request = leg.next("workspace attach forwarded to worker").await;
        let request: Value = serde_json::from_str(request.to_text().expect("text request"))
            .expect("workspace attach request");
        assert_eq!(request["type"], "workspace_attach");
        publish(harness, door, json!([subscribe_op(leg.id(), &[selector])])).await;
        let snapshot = python_snapshot(&request["request_id"]);
        leg.send(Message::text(snapshot.to_string())).await;
    };
    let (result, ()) = within("gclient receives the attached-workspace snapshot", async {
        tokio::join!(attach, answer)
    })
    .await;
    let snapshot = result.expect("workspace attach reply");
    assert_eq!(
        json!(snapshot.snapshot.daemon_epoch),
        stamp["daemon_epoch"],
        "the snapshot must carry the epoch of the events that follow it"
    );
    snapshot
}

/// The worker's snapshot reply, stamped by the worker as the real one is.
fn python_snapshot(request_id: &Value) -> Value {
    let mut snapshot: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/terminal_ws_golden/workspace_snapshot.json"
    ))
    .expect("workspace snapshot fixture");
    snapshot["request_id"] = request_id.clone();
    snapshot["snapshot"] = json!({"daemon_epoch": PYTHON_EPOCH, "seq": PYTHON_SEQ - 1});
    snapshot
}

fn workspace_publications() -> (WorkspaceEvent, Vec<Value>) {
    workspace_fragments(PYTHON_SEQ + 1, 12_000)
}

fn workspace_fragments(sequence: u64, panes: u64) -> (WorkspaceEvent, Vec<Value>) {
    let mut wire: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
    ))
    .expect("workspace event fixture");
    wire["daemon_epoch"] = json!(PYTHON_EPOCH);
    wire["seq"] = json!(sequence);
    let pane = wire["panes"][0].clone();
    wire["panes"] = Value::Array(
        (1..=u128::from(panes))
            .map(|index| {
                let mut row = pane.clone();
                row["id"] = json!(Uuid::from_u128(index));
                row["ref"] = json!(index);
                row
            })
            .collect(),
    );
    let raw = wire.to_string();
    if panes == 12_000 {
        assert!(raw.len() > TERMINAL_LIST_MAX_ENCODED_BYTES);
    }
    let filter =
        json!({"type": "workspace_event", "workspace_id": WORKSPACE, "project_id": PROJECT});
    let ops: Vec<_> = fragment_event(
        "workspace_event",
        WORKSPACE,
        WORKSPACE,
        sequence,
        raw.as_bytes(),
    )
    .expect("split oversized workspace event")
    .into_iter()
    .map(|frame| publication(&filter, frame.to_string()))
    .collect();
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
        ..
    } = connect(mode).await;
    let terminal = python_terminal_event();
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
    assert!(ops.len() >= 3, "needs separate operations and requests");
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

async fn inventory_stamp(client: &LiveDaemon) -> Value {
    let response = within(
        "gclient fetches terminal inventory",
        client.send(json!({"type": "terminal_list", "request_id": "recovery-inventory"})),
    )
    .await
    .expect("inventory response");
    response["snapshot"].clone()
}

async fn reconnect(fixture: &mut Fixture, generation: gobby_client::daemon::Generation) {
    let client = fixture.client.clone();
    let reconnect = tokio::spawn(async move { client.reconnect(generation).await });
    fixture.leg = welcome(&mut fixture.harness).await;
    let current = within("gclient resubscribes on reconnect", reconnect)
        .await
        .expect("reconnect task")
        .expect("reconnect accepted");
    assert!(current > generation);
}

#[tokio::test]
async fn lease_only_gap_refuses_admission_and_gclient_recovers_current_inventory() {
    let mut fixture = connect(RouteBackend::Native).await;
    let previous = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &previous,
    )
    .await;
    let (_, pending) = workspace_fragments(PYTHON_SEQ, 1);
    publish(&fixture.harness, &fixture.door, json!([pending[0]])).await;
    let (mut unaffected, unaffected_leg) =
        super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(unaffected_leg.id(), &["agent_event"])]),
    )
    .await;
    let (status, mut events) = fixture.client.subscribe();
    let handle = fixture.handle.as_ref().expect("native lease handle");
    let retired = handle.retire().expect("retire the native lease");
    retired.settle().await;

    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([
            super::publish_op(&python_terminal_event()),
            publication(&marker, MARKER.into())
        ]),
    )
    .await;
    assert_eq!(
        unaffected
            .text("unrelated operation during the lease gap")
            .await,
        MARKER
    );
    let event = within("subscriber disconnects at the lease gap", events.recv())
        .await
        .expect("gclient event");
    assert!(
        matches!(event, DaemonEvent::Disconnected { .. }),
        "expected reconnect instead of an old-epoch event: {event:?}"
    );

    let bearer = format!("Bearer {}", key());
    let request = super::upgrade_request(DIRECT, &[("authorization", &bearer)]);
    let (_, head, _) = super::handshake(fixture.address, request).await;
    assert_eq!(
        super::status(&head),
        503,
        "no admission during the lease gap"
    );
    fixture
        .harness
        .assert_no_leg("no worker leg during the lease gap");

    let replacement = publish_inventory_state(fixture.backend, &key())
        .context
        .extension::<TerminalHandle>()
        .and_then(|new_handle| new_handle.retire())
        .expect("replacement lease");
    handle.bind(replacement.clone());
    reconnect(&mut fixture, status.generation).await;
    let snapshot = inventory_stamp(&fixture.client).await;
    assert_eq!(snapshot, replacement.inventory_snapshot());
    assert_ne!(snapshot["daemon_epoch"], previous["daemon_epoch"]);
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &snapshot,
    )
    .await;
    let (_, mut recovered) = fixture.client.subscribe();
    publish(
        &fixture.harness,
        &fixture.door,
        json!([pending[1], publication(&marker, MARKER.into()),]),
    )
    .await;
    assert_eq!(
        within(
            "retired lease's fragment tail stays discarded",
            recovered.recv()
        )
        .await
        .expect("gclient event"),
        DaemonEvent::Message(marker),
    );
}

#[tokio::test]
async fn workspace_replies_are_older_than_events_published_while_they_were_read() {
    let mut fixture = connect(RouteBackend::Native).await;
    let epoch = inventory_stamp(&fixture.client).await["daemon_epoch"].clone();
    let (mut wire, mut leg) = super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let selector = format!("workspace_event:workspace_id={WORKSPACE}");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(leg.id(), &[&selector])]),
    )
    .await;
    for (kind, sequence) in [
        ("workspace_attach", PYTHON_SEQ),
        ("workspace_snapshot", PYTHON_SEQ + 1),
    ] {
        for request_id in ["refused", "served"] {
            let request = json!({"type": kind, "request_id": request_id, "workspace": WORKSPACE});
            wire.send(Message::text(request.to_string())).await;
            let forwarded = leg.next("workspace read forwarded to worker").await;
            assert_eq!(forwarded, Message::text(request.to_string()));
        }
        let refusal = json!({
            "type": "workspace_error", "request_id": "refused", "code": "not_found", "reason": "gone",
        })
        .to_string();
        leg.send(Message::text(refusal.clone())).await;
        assert_eq!(wire.text("a refusal passes unchanged").await, refusal);

        // The worker has read its rows. This event is news to them.
        let (_, ops) = workspace_fragments(sequence, 1);
        publish(&fixture.harness, &fixture.door, Value::Array(ops)).await;
        let event: Value = serde_json::from_str(&wire.text("event during the read").await)
            .expect("workspace event");
        assert_eq!(event["type"], "workspace_event");
        assert_eq!(event["daemon_epoch"], epoch);

        let mut expected = python_snapshot(&json!("served"));
        leg.send(Message::text(expected.to_string())).await;
        let reply: Value = serde_json::from_str(&wire.text("workspace snapshot").await)
            .expect("workspace snapshot");
        assert_eq!(reply["snapshot"]["daemon_epoch"], epoch, "{kind}");
        assert!(
            reply["snapshot"]["seq"]
                .as_u64()
                .expect("snapshot sequence")
                < event["seq"].as_u64().expect("event sequence"),
            "{kind} must not claim an event its rows lack"
        );
        expected["snapshot"] = reply["snapshot"].clone();
        assert_eq!(reply, expected, "{kind} changes nothing but the stamp");
    }
}

#[tokio::test]
async fn a_workspace_reply_that_outlives_its_lease_closes_the_socket() {
    let mut fixture = connect(RouteBackend::Native).await;
    let (mut wire, mut leg) = super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let request =
        json!({"type": "workspace_attach", "request_id": "crossing", "workspace": WORKSPACE});
    wire.send(Message::text(request.to_string())).await;
    leg.next("workspace attach forwarded to worker").await;

    let handle = fixture.handle.as_ref().expect("native lease handle");
    let retired = handle.retire().expect("retire the native lease");
    retired.settle().await;
    let replacement = publish_inventory_state(fixture.backend, &key())
        .context
        .extension::<TerminalHandle>()
        .and_then(|new_handle| new_handle.retire())
        .expect("replacement lease");
    handle.bind(replacement);

    let snapshot = python_snapshot(&json!("crossing"));
    leg.send(Message::text(snapshot.to_string())).await;
    assert_eq!(
        wire.close_code("a snapshot of the old lease").await,
        u16::from(super::CloseCode::Restart),
        "the client must reconnect and read rows under the new lease"
    );
}

#[tokio::test]
async fn invalid_fragments_leave_subscribers_connected_and_send_no_partial_event() {
    let mut fixture = connect(RouteBackend::Native).await;
    let stamp = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (_, mut events) = fixture.client.subscribe();
    let (row, mut ops) = workspace_fragments(PYTHON_SEQ, 1);
    let mut invalid: Value =
        serde_json::from_str(ops[0]["frames"][0].as_str().expect("wire fragment"))
            .expect("fragment envelope");
    invalid["payload"] = json!("invalid base64!");
    ops[0]["frames"][0] = json!(invalid.to_string());
    for op in ops {
        publish(&fixture.harness, &fixture.door, json!([op])).await;
    }
    let terminal = python_terminal_event();
    let terminal_fragments = fragment_event(
        "terminal_event",
        &TERMINAL.to_string(),
        &TERMINAL.to_string(),
        PYTHON_SEQ,
        terminal.to_string().as_bytes(),
    )
    .expect("synthetic terminal fragments");
    for frame in terminal_fragments {
        publish(
            &fixture.harness,
            &fixture.door,
            json!([publication(&terminal, frame.to_string())]),
        )
        .await;
    }
    let (_, mut mismatched) = workspace_fragments(PYTHON_SEQ + 1, 1);
    let original = mismatched[1].clone();
    mismatched[1]["filter"]["project_id"] = json!("different-project");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([mismatched[0], mismatched[1], original]),
    )
    .await;
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within(
            "invalid event neither reaches nor closes gclient",
            events.recv()
        )
        .await
        .expect("gclient event"),
        DaemonEvent::Message(marker),
        "invalid assembly for {} must never become observable",
        row.workspace_id,
    );
}

#[tokio::test]
async fn replacement_worker_cannot_complete_the_old_workers_workspace_event() {
    let mut fixture = connect(RouteBackend::Native).await;
    let stamp = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (status, mut events) = fixture.client.subscribe();
    let (_, pending) = workspace_fragments(PYTHON_SEQ, 1);
    publish(&fixture.harness, &fixture.door, json!([pending[0]])).await;
    let old_token = fixture.harness.token.clone();
    let old_generation = fixture.harness.generation.clone();
    fixture.harness.rotate(super::TOKEN_B);
    let new_generation = fixture
        .harness
        .bind_settings(settings(
            TERMINAL_WS_FRAGMENT_MAX_WRAPPED_BYTES as u64,
            30,
            10,
        ))
        .await;
    assert_ne!(new_generation, old_generation);
    assert_eq!(
        super::publish_as(
            fixture.harness.native.clone(),
            old_token,
            old_generation,
            json!([pending[1]])
        )
        .await,
        StatusCode::FORBIDDEN,
    );
    assert!(matches!(
        within("worker rebind closes old socket", events.recv())
            .await
            .expect("gclient event"),
        DaemonEvent::Disconnected { .. }
    ));
    reconnect(&mut fixture, status.generation).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (_, mut events) = fixture.client.subscribe();
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([pending[1], publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within("old worker's fragment tail stays discarded", events.recv())
            .await
            .expect("gclient event"),
        DaemonEvent::Message(marker)
    );
}

#[tokio::test]
async fn interleaved_sets_share_one_stamp_per_event_across_different_subscriptions() {
    let mut fixture = connect(RouteBackend::Native).await;
    let stamp = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (second, mut second_leg) = live_client(&mut fixture.harness, fixture.address).await;
    let selector = format!("workspace_event:project_id={PROJECT}");
    attach_workspace_selected(
        &fixture.harness,
        &fixture.door,
        &second,
        &mut second_leg,
        &stamp,
        &selector,
    )
    .await;
    let (_, mut left) = fixture.client.subscribe();
    let (_, mut right) = second.subscribe();
    let (first_row, first) = workspace_fragments(PYTHON_SEQ, 1);
    let (second_row, second_ops) = workspace_fragments(PYTHON_SEQ + 1, 2);
    publish(
        &fixture.harness,
        &fixture.door,
        json!([first[0], second_ops[0]]),
    )
    .await;
    publish(
        &fixture.harness,
        &fixture.door,
        json!([first[1], second_ops[1]]),
    )
    .await;

    let mut previous = stamp["seq"].as_u64().expect("inventory sequence");
    for row in [first_row, second_row] {
        let (first, second) = within(
            "both subscription filters receive the completed event",
            async { tokio::join!(left.recv(), right.recv()) },
        )
        .await;
        let (DaemonEvent::Workspace(first), DaemonEvent::Workspace(second)) = (
            first.expect("workspace recipient"),
            second.expect("project recipient"),
        ) else {
            panic!("both subscribers must receive a workspace event");
        };
        assert_eq!(
            first, second,
            "one publication stamp for all matching recipients"
        );
        assert_eq!(
            first.panes, row.panes,
            "interleaved fragments keep their own rows"
        );
        assert_eq!(
            first.daemon_epoch,
            stamp["daemon_epoch"].as_str().expect("lease epoch")
        );
        assert!(previous < first.seq);
        previous = first.seq;
    }
}

fn oversized_fragments() -> Vec<Value> {
    let mut row: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
    ))
    .expect("workspace event fixture");
    row["daemon_epoch"] = json!(PYTHON_EPOCH);
    row["seq"] = json!(PYTHON_SEQ);
    let mut bytes = row.to_string().into_bytes();
    bytes.resize(TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES, b' ');
    let mut fragments = fragment_event("workspace_event", WORKSPACE, WORKSPACE, PYTHON_SEQ, &bytes)
        .expect("encode an event at the byte cap");
    fragments.last_mut().expect("last fragment")["more"] = json!(true);
    let mut extra = fragments[0].clone();
    extra["payload"] = json!("IA==");
    extra["fragment_index"] = json!(fragments.len());
    fragments.push(extra.clone());
    extra["fragment_index"] = json!(fragments.len());
    extra["more"] = json!(false);
    fragments.push(extra);
    fragments
}

#[tokio::test]
async fn proxy_preserves_complete_terminal_and_workspace_fragment_bytes() {
    let mut fixture = connect(RouteBackend::Proxy).await;
    let (mut wire, leg) = super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let selector = format!("workspace_event:workspace_id={WORKSPACE}");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(leg.id(), &["terminal_event", &selector]),]),
    )
    .await;
    let terminal = python_terminal_event();
    let terminal_bytes = format!(" {} ", terminal);
    let (_, fragments) = workspace_fragments(PYTHON_SEQ + 1, 1);
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&terminal, terminal_bytes.clone())]),
    )
    .await;
    assert_eq!(
        wire.text("unaltered proxy terminal frame").await,
        terminal_bytes
    );
    for op in fragments {
        let frame = op["frames"][0].as_str().expect("fragment JSON");
        publish(&fixture.harness, &fixture.door, json!([&op])).await;
        assert_eq!(wire.text("unaltered proxy workspace fragment").await, frame);
    }
}

#[tokio::test]
async fn overbound_workspace_stream_resyncs_only_subscribers_and_drops_its_tail() {
    let mut fixture = connect(RouteBackend::Native).await;
    let first = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &first,
    )
    .await;
    let (status, mut events) = fixture.client.subscribe();
    let (mut affected, affected_leg) =
        super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let (mut unaffected, unaffected_leg) =
        super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let selector = format!("workspace_event:workspace_id={WORKSPACE}");
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([
            subscribe_op(affected_leg.id(), &[&selector]),
            subscribe_op(unaffected_leg.id(), &["agent_event"]),
        ]),
    )
    .await;
    let filter = json!({"type": "workspace_event", "workspace_id": WORKSPACE});
    let mut overbound = oversized_fragments();
    let tail = overbound.pop().expect("fragment after the byte cap");
    for frame in overbound {
        publish(
            &fixture.harness,
            &fixture.door,
            json!([publication(&filter, frame.to_string())]),
        )
        .await;
    }
    let close = affected
        .next("over-bound workspace event closes affected subscriber")
        .await;
    assert!(
        matches!(close, Message::Close(Some(frame)) if frame.code == super::CloseCode::Restart),
        "expected a retryable close before any fragments reached the socket"
    );
    let disconnected = within(
        "over-bound workspace event disconnects gclient",
        events.recv(),
    )
    .await
    .expect("gclient disconnect event");
    assert!(matches!(disconnected, DaemonEvent::Disconnected { .. }));

    reconnect(&mut fixture, status.generation).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &first,
    )
    .await;
    let roster = inventory_stamp(&fixture.client).await;
    assert_eq!(
        roster["daemon_epoch"], first["daemon_epoch"],
        "fresh roster under the same lease"
    );
    let (_, mut recovered_events) = fixture.client.subscribe();
    publish(
        &fixture.harness,
        &fixture.door,
        json!([
            publication(&filter, tail.to_string()),
            publication(&marker, MARKER.into()),
        ]),
    )
    .await;
    assert_eq!(
        unaffected
            .text("unrelated subscriber stays connected")
            .await,
        MARKER
    );
    assert_eq!(
        within(
            "the cap tombstone protects the reconnected subscriber",
            recovered_events.recv()
        )
        .await
        .expect("gclient event"),
        DaemonEvent::Message(marker),
    );
}

/// The agreed limit on unfinished fragment sets per worker binding.
const OPEN_SETS: usize = 16;
const OTHER_PROJECT: &str = "44444444-4444-4444-8444-444444444444";

/// A fragmented event for one of many other workspaces in `OTHER_PROJECT`.
fn other_workspace(index: usize) -> (String, Vec<Value>) {
    let workspace = Uuid::from_u128(1_000 + index as u128).to_string();
    let mut wire: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
    ))
    .expect("workspace event fixture");
    wire["daemon_epoch"] = json!(PYTHON_EPOCH);
    wire["seq"] = json!(PYTHON_SEQ);
    wire["workspace_id"] = json!(workspace);
    wire["project_id"] = json!(OTHER_PROJECT);
    let filter =
        json!({"type": "workspace_event", "workspace_id": workspace, "project_id": OTHER_PROJECT});
    let ops: Vec<_> = fragment_event(
        "workspace_event",
        &workspace,
        &workspace,
        PYTHON_SEQ,
        wire.to_string().as_bytes(),
    )
    .expect("split the other workspace's event")
    .into_iter()
    .map(|frame| publication(&filter, frame.to_string()))
    .collect();
    assert_eq!(ops.len(), 2, "one opening and one closing fragment");
    (workspace, ops)
}

/// One attached gclient, and one raw subscriber that wants only `agent_event`.
async fn attached_with_bystander() -> (Fixture, Value, super::Public, Leg) {
    // Global, so the test's output also shows what worker and blocking threads log.
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_test_writer()
        .try_init();
    let mut fixture = connect(RouteBackend::Native).await;
    let stamp = inventory_stamp(&fixture.client).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (bystander, leg) = super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(leg.id(), &["agent_event"])]),
    )
    .await;
    (fixture, stamp, bystander, leg)
}

#[tokio::test]
async fn a_publish_outside_the_current_binding_is_refused_before_it_is_staged() {
    let (fixture, _, _bystander, _leg) = attached_with_bystander().await;
    let (_, mut events) = fixture.client.subscribe();
    let (_, workspace) = workspace_fragments(PYTHON_SEQ, 1);
    let mut ops = vec![super::publish_op(&python_terminal_event())];
    ops.extend(workspace);

    // A staged publish would park here, before its commit, and never answer.
    let held = fixture.harness.native.hold_next(Site::Publish);
    let body = json!({"generation": "0".repeat(32), "ops": ops}).to_string();
    let request = private_request(PUBLISH, Some(SECRET), Some(&fixture.harness.token), body);
    let peer = LOOPBACK.parse().expect("fixture worker peer");
    let response = within(
        "a refusal before the commit",
        Box::pin(fixture.door.handle(request, peer, false)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    held.release();

    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within("the refused events reach nobody", events.recv())
            .await
            .expect("gclient event"),
        DaemonEvent::Message(marker)
    );
}

#[tokio::test]
async fn misordered_or_undecodable_sets_disconnect_nobody() {
    let (fixture, _, _bystander, _leg) = attached_with_bystander().await;
    let (_, mut events) = fixture.client.subscribe();
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");

    // The tail skips an index, which drops the set. The correct tail then has
    // no open set, so it is dropped too. No set stays open to expire later.
    let (_, ordered) = workspace_fragments(PYTHON_SEQ, 1);
    let mut skipped = ordered[1].clone();
    let mut frame: Value =
        serde_json::from_str(skipped["frames"][0].as_str().expect("wire fragment"))
            .expect("fragment envelope");
    frame["fragment_index"] = json!(2);
    skipped["frames"][0] = json!(frame.to_string());
    publish(
        &fixture.harness,
        &fixture.door,
        json!([ordered[0], skipped, ordered[1]]),
    )
    .await;
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within(
            "a misordered set neither reaches nor closes gclient",
            events.recv()
        )
        .await
        .expect("gclient event"),
        DaemonEvent::Message(marker.clone()),
        "misordered set"
    );

    // Every envelope is valid, but the rebuilt event is not JSON.
    let (_, valid) = workspace_fragments(PYTHON_SEQ + 1, 1);
    let mut broken = serde_json::to_vec(&json!({"workspace_id": WORKSPACE})).expect("event");
    broken.pop();
    for frame in fragment_event(
        "workspace_event",
        WORKSPACE,
        WORKSPACE,
        PYTHON_SEQ + 1,
        &broken,
    )
    .expect("split the truncated event")
    {
        publish(
            &fixture.harness,
            &fixture.door,
            json!([publication(&valid[0]["filter"], frame.to_string())]),
        )
        .await;
    }
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within(
            "an undecodable event neither reaches nor closes gclient",
            events.recv()
        )
        .await
        .expect("gclient event"),
        DaemonEvent::Message(marker),
        "undecodable event"
    );
}

#[tokio::test]
async fn one_set_too_many_drops_only_the_oldest_and_the_open_sets_complete() {
    let (mut fixture, stamp, mut bystander, _leg) = attached_with_bystander().await;
    // A raw subscriber: gclient drops events of a workspace it is not attached to.
    let (mut holder, holder_leg) =
        super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let selector = format!("workspace_event:project_id={OTHER_PROJECT}");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(holder_leg.id(), &[selector.as_str()])]),
    )
    .await;
    let (_, mut events) = fixture.client.subscribe();
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    let (_, oldest) = workspace_fragments(PYTHON_SEQ, 1);
    let others: Vec<_> = (0..OPEN_SETS).map(other_workspace).collect();
    publish(&fixture.harness, &fixture.door, json!([oldest[0]])).await;
    let opening = others.iter().map(|(_, ops)| ops[0].clone()).collect();
    publish(&fixture.harness, &fixture.door, Value::Array(opening)).await;
    publish(&fixture.harness, &fixture.door, json!([oldest[1]])).await;
    let evicted = within("the evicted set's subscriber resyncs", events.recv())
        .await
        .expect("gclient event");
    assert!(
        matches!(evicted, DaemonEvent::Disconnected { .. }),
        "the oldest of {} sets must be lost: {evicted:?}",
        OPEN_SETS + 1
    );

    let closing = others.iter().map(|(_, ops)| ops[1].clone()).collect();
    publish(&fixture.harness, &fixture.door, Value::Array(closing)).await;
    let mut previous = stamp["seq"].as_u64().expect("inventory sequence");
    for (index, (workspace, _)) in others.iter().enumerate() {
        let context = format!("open set {index} of {OPEN_SETS} completes");
        let event: Value =
            serde_json::from_str(&holder.text(&context).await).expect("workspace event JSON");
        assert_eq!(event["type"], "workspace_event", "{context}");
        assert_eq!(event["workspace_id"], json!(workspace), "{context}");
        assert_eq!(event["daemon_epoch"], stamp["daemon_epoch"], "{context}");
        let seq = event["seq"].as_u64().expect("event sequence");
        assert!(previous < seq, "{context}");
        previous = seq;
    }
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        bystander.text("unrelated subscriber stays connected").await,
        MARKER
    );
}

#[tokio::test]
async fn an_expired_set_resyncs_its_subscriber_and_never_completes() {
    let (mut fixture, stamp, mut bystander, _leg) = attached_with_bystander().await;
    let (status, mut events) = fixture.client.subscribe();
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    let (_, late) = workspace_fragments(PYTHON_SEQ, 1);
    let opened = Instant::now();
    publish(&fixture.harness, &fixture.door, json!([late[0]])).await;

    // Nothing else is published while the set ages, so only a timer can close
    // the subscriber. `within` allows 5 s, which is the age limit itself.
    let grace = TERMINAL_WS_FRAGMENT_REASSEMBLY_TIMEOUT + Duration::from_secs(5);
    let first = match tokio::time::timeout(grace, events.recv()).await {
        Ok(event) => event.expect("gclient event"),
        Err(_) => {
            // Without a close, the marker shows that the socket is still open.
            publish(
                &fixture.harness,
                &fixture.door,
                json!([publication(&marker, MARKER.into())]),
            )
            .await;
            within("gclient still reads its socket", events.recv())
                .await
                .expect("gclient event")
        }
    };
    assert!(
        matches!(first, DaemonEvent::Disconnected { .. }),
        "the age limit alone must close the subscriber, got {first:?}"
    );
    assert!(
        opened.elapsed() >= TERMINAL_WS_FRAGMENT_REASSEMBLY_TIMEOUT,
        "the subscriber must not lose its socket before the age limit"
    );

    reconnect(&mut fixture, status.generation).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    let (_, mut recovered) = fixture.client.subscribe();
    publish(
        &fixture.harness,
        &fixture.door,
        json!([late[1], publication(&marker, MARKER.into())]),
    )
    .await;
    assert_eq!(
        within("the late fragment completes nothing", recovered.recv())
            .await
            .expect("gclient event"),
        DaemonEvent::Message(marker),
    );
    assert_eq!(
        bystander.text("unrelated subscriber stays connected").await,
        MARKER
    );
}

#[tokio::test]
async fn several_overbound_events_close_each_affected_socket_once() {
    let (mut fixture, stamp, mut bystander, _leg) = attached_with_bystander().await;
    let (mut affected, affected_leg) =
        super::admit_at(&mut fixture.harness, fixture.address, DIRECT).await;
    let selector = format!("workspace_event:workspace_id={WORKSPACE}");
    publish(
        &fixture.harness,
        &fixture.door,
        json!([subscribe_op(affected_leg.id(), &[&selector])]),
    )
    .await;
    let (status, mut events) = fixture.client.subscribe();
    let marker: Value = serde_json::from_str(MARKER).expect("marker JSON");
    let filter = json!({"type": "workspace_event", "workspace_id": WORKSPACE});
    let mut crossing = Vec::new();
    for sequence in [PYTHON_SEQ, PYTHON_SEQ + 1] {
        let mut frames = oversized_fragments();
        for frame in &mut frames {
            frame["message_seq"] = json!(sequence);
        }
        frames.pop();
        let over = frames.pop().expect("fragment that crosses the byte cap");
        for frame in frames {
            publish(
                &fixture.harness,
                &fixture.door,
                json!([publication(&filter, frame.to_string())]),
            )
            .await;
        }
        crossing.push(publication(&filter, over.to_string()));
    }
    // Both events cross the byte cap in one request, before any reconnect.
    publish(&fixture.harness, &fixture.door, Value::Array(crossing)).await;
    let close = affected
        .next("over-bound events close the raw subscriber")
        .await;
    assert!(
        matches!(&close, Message::Close(Some(frame)) if frame.code == super::CloseCode::Restart),
        "expected one retryable close before any fragment reached the socket"
    );
    let after = within("the raw stream ends after its close", affected.ws.next()).await;
    assert!(
        !matches!(after, Some(Ok(_))),
        "nothing may follow the one close"
    );
    let lost = within("over-bound events disconnect gclient", events.recv())
        .await
        .expect("gclient event");
    assert!(matches!(lost, DaemonEvent::Disconnected { .. }));

    reconnect(&mut fixture, status.generation).await;
    attach_workspace(
        &fixture.harness,
        &fixture.door,
        &fixture.client,
        &mut fixture.leg,
        &stamp,
    )
    .await;
    publish(
        &fixture.harness,
        &fixture.door,
        json!([publication(&marker, MARKER.into())]),
    )
    .await;
    // The same receiver saw the first disconnect, so a second would show here.
    within("the recovered client reads up to the marker", async {
        loop {
            match events.recv().await.expect("gclient event") {
                DaemonEvent::Message(message) if message == marker => break,
                DaemonEvent::Disconnected { .. } => panic!("a second disconnect for one outage"),
                DaemonEvent::Workspace(_) => panic!("a lost event was delivered"),
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(
        bystander.text("unrelated subscriber stays connected").await,
        MARKER
    );
}
