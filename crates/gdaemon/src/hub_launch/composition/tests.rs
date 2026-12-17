use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::timeout;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, rig};
use crate::node_commands::{CONTRACT_VERSION, CommandFrame, ReplyFrame, SpawnCommand};
use crate::nodes::registry::CommandReceiver;

const HUB: Uuid = Uuid::from_u128(1);
const NODE: Uuid = Uuid::from_u128(2);
const WINDOW: Duration = Duration::from_secs(1);

fn spawn_frame() -> SpawnCommand {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/node_commands/corpus.json"
    ))
    .unwrap();
    let command = corpus["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "command.agent.spawn")
        .unwrap();
    serde_json::from_str(command["json"].as_str().unwrap()).unwrap()
}

fn identity(machine_id: Uuid, command: &SpawnCommand) -> LaunchIdentity {
    let payload = &command.payload;
    LaunchIdentity {
        attempt_id: command.request_id.parse().unwrap(),
        machine_id,
        project_id: payload.project_id.parse().unwrap(),
        run_id: payload.run_id.parse().unwrap(),
        child_session_id: payload.session_id.parse().unwrap(),
        parent_session_id: payload
            .parent_session_id
            .as_deref()
            .unwrap()
            .parse()
            .unwrap(),
        terminal_id: Some(payload.terminal_id.parse().unwrap()),
    }
}

fn connect(nodes: &Registry, machine: Uuid) -> CommandReceiver {
    let (id, _close, commands) = nodes.register(machine);
    assert!(nodes.mark_live(machine, id));
    commands
}

fn local_request<'a>(
    payload: &'a SpawnPayload,
    machine: &'a str,
    argv: &'a [String],
    env: &'a BTreeMap<String, String>,
) -> HubLaunchRequest<'a> {
    HubLaunchRequest {
        argv,
        env,
        project_id: &payload.project_id,
        machine_id: machine,
        child_session_id: &payload.session_id,
        parent_session_id: payload.parent_session_id.as_deref().unwrap(),
        agent_run_id: &payload.run_id,
        title: Some("fixture launch"),
        auth_cli: &payload.provider,
        cwd: "/fixture/checkout",
        timeout_ms: NonZeroU32::new(2500).unwrap(),
        retry_terminal_id: Some(&payload.terminal_id),
    }
}

#[tokio::test(start_paused = true)]
async fn local_attempt_returns_worker_launch_without_contacting_node() {
    let frame = spawn_frame();
    let payload = &frame.payload;
    let nodes = Registry::default();
    let mut node = connect(&nodes, NODE);
    let worker = rig([Answer::Reply(json!({
        "_type": "SpawnResult", "success": true, "run_id": payload.run_id,
        "child_session_id": payload.session_id, "status": "pending", "pid": 321,
        "terminal_id": payload.terminal_id, "retryable_infrastructure": false
    }))]);
    let argv = [
        "/fixture/sandbox".to_owned(),
        "argument with spaces".to_owned(),
    ];
    let env = BTreeMap::from([("FIXTURE_ENV".to_owned(), "literal value".to_owned())]);
    let hub = HUB.to_string();
    let request = local_request(payload, &hub, &argv, &env);
    let expected_request = serde_json::to_value(&request).unwrap();

    let receipt = dispatch_launch(
        &worker.ops,
        &nodes,
        HUB,
        AdmittedLaunch {
            identity: identity(HUB, &frame),
            route: LaunchRoute::Hub(request),
        },
        Instant::now() + WINDOW,
    )
    .await;

    assert_eq!(receipt.identity, identity(HUB, &frame));
    let LaunchOutcome::HubReply(reply) = receipt.outcome else {
        panic!("expected hub reply, got {:?}", receipt.outcome);
    };
    assert!(reply.success);
    assert_eq!(reply.pid, Some(321));
    assert_eq!(
        reply.terminal_id.as_deref(),
        Some(payload.terminal_id.as_str())
    );
    assert_eq!(
        worker.worker.frames(),
        [("agent_runtime_spawn".to_owned(), expected_request)]
    );
    assert!(timeout(WINDOW, node.recv()).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn lost_worker_reply_retains_attempt_after_one_dispatch() {
    let frame = spawn_frame();
    let nodes = Registry::default();
    let mut node = connect(&nodes, NODE);
    let worker = rig([Answer::Lost]);
    let hub = HUB.to_string();
    let argv = ["/fixture/sandbox".to_owned()];
    let env = BTreeMap::new();

    let receipt = dispatch_launch(
        &worker.ops,
        &nodes,
        HUB,
        AdmittedLaunch {
            identity: identity(HUB, &frame),
            route: LaunchRoute::Hub(local_request(&frame.payload, &hub, &argv, &env)),
        },
        Instant::now() + WINDOW,
    )
    .await;

    assert_eq!(
        receipt,
        LaunchReceipt {
            identity: identity(HUB, &frame),
            outcome: LaunchOutcome::InDoubt
        }
    );
    assert_eq!(worker.worker.ops(), ["agent_runtime_spawn"]);
    assert!(timeout(WINDOW, node.recv()).await.is_err());
}

async fn remote_outcome(reply: Option<Value>) -> LaunchOutcome {
    let frame = spawn_frame();
    let nodes = Registry::default();
    let mut node = connect(&nodes, NODE);
    let mut other_node = connect(&nodes, Uuid::from_u128(3));
    let worker = rig([]);
    let deadline = Instant::now() + WINDOW;
    let launch = AdmittedLaunch {
        identity: identity(NODE, &frame),
        route: LaunchRoute::Node(Box::new(frame.payload.clone())),
    };
    let peer = async {
        let command = timeout(WINDOW, node.recv()).await.ok().flatten();
        if let (Some(_), Some(reply)) = (&command, reply) {
            node.resolve(serde_json::from_value::<ReplyFrame>(reply).unwrap());
        }
        let duplicate = timeout(2 * WINDOW, node.recv()).await;
        (command, duplicate)
    };

    let (receipt, (command, duplicate), alternate) = tokio::join!(
        dispatch_launch(&worker.ops, &nodes, HUB, launch, deadline),
        peer,
        timeout(3 * WINDOW, other_node.recv())
    );

    assert_eq!(command, Some(CommandFrame::Spawn(Box::new(frame.clone()))));
    assert_eq!(receipt.identity, identity(NODE, &frame));
    assert!(worker.worker.frames().is_empty());
    assert!(duplicate.is_err());
    assert!(alternate.is_err());
    receipt.outcome
}

fn accepted_reply() -> Value {
    json!({
        "type": "reply", "v": CONTRACT_VERSION, "request_id": spawn_frame().request_id,
        "ok": true, "result": {"accepted": true}
    })
}

#[tokio::test(start_paused = true)]
async fn remote_attempt_returns_node_acceptance() {
    assert_eq!(
        remote_outcome(Some(accepted_reply())).await,
        LaunchOutcome::NodeAccepted
    );
}

#[tokio::test(start_paused = true)]
async fn remote_timeout_retains_attempt_after_one_dispatch() {
    assert_eq!(remote_outcome(None).await, LaunchOutcome::InDoubt);
}

#[tokio::test(start_paused = true)]
async fn remote_reply_at_wrong_protocol_version_is_in_doubt() {
    let mut reply = accepted_reply();
    reply["v"] = json!(CONTRACT_VERSION + 1);
    assert_eq!(remote_outcome(Some(reply)).await, LaunchOutcome::InDoubt);
}

#[tokio::test(start_paused = true)]
async fn remote_reply_to_another_request_is_in_doubt() {
    let mut reply = accepted_reply();
    reply["request_id"] = json!(Uuid::from_u128(90));
    assert_eq!(remote_outcome(Some(reply)).await, LaunchOutcome::InDoubt);
}

#[tokio::test(start_paused = true)]
async fn node_refusal_and_ambiguous_errors_have_distinct_outcomes() {
    let mut reply = json!({
        "type": "reply", "v": CONTRACT_VERSION, "request_id": spawn_frame().request_id,
        "ok": false,
        "error": {"code": "invalid_payload", "message": "fixture refusal", "stage": "none"}
    });
    assert_eq!(
        remote_outcome(Some(reply.clone())).await,
        LaunchOutcome::NotDispatched
    );
    reply["error"]["stage"] = json!("partial");
    assert_eq!(
        remote_outcome(Some(reply.clone())).await,
        LaunchOutcome::InDoubt
    );
    reply["error"]["stage"] = json!("none");
    reply["error"]["code"] = json!("command_failed");
    assert_eq!(remote_outcome(Some(reply)).await, LaunchOutcome::InDoubt);
}

#[tokio::test(start_paused = true)]
async fn crossed_scope_and_expired_deadline_are_refused_before_dispatch() {
    let frame = spawn_frame();
    let nodes = Registry::default();
    let mut node = connect(&nodes, NODE);
    let worker = rig([]);
    let mut wrong_payload = frame.payload.clone();
    wrong_payload.project_id = Uuid::from_u128(90).to_string();

    for (machine, payload, deadline) in [
        (NODE, wrong_payload, Instant::now() + WINDOW),
        (HUB, frame.payload.clone(), Instant::now() + WINDOW),
        (NODE, frame.payload.clone(), Instant::now()),
    ] {
        let receipt = dispatch_launch(
            &worker.ops,
            &nodes,
            HUB,
            AdmittedLaunch {
                identity: identity(machine, &frame),
                route: LaunchRoute::Node(Box::new(payload)),
            },
            deadline,
        )
        .await;
        assert_eq!(
            receipt,
            LaunchReceipt {
                identity: identity(machine, &frame),
                outcome: LaunchOutcome::NotDispatched,
            }
        );
    }
    assert!(worker.worker.frames().is_empty());
    assert!(timeout(WINDOW, node.recv()).await.is_err());
}
