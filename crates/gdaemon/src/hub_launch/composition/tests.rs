use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_ai::llm::endpoint_prepare::ModelLookup;
use gobby_core::route_family::BoxFut;
use gobby_terminals::local_spawn::{LocalSpawn, SpawnOutcome, ThemeSource};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::*;
use crate::hub_launch::native::{
    NativeLaunches, NativeRuntime, Surroundings, launch_natively, route_launch,
};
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
    outcome_of(spawn_frame(), reply).await
}

async fn outcome_of(frame: SpawnCommand, reply: Option<Value>) -> LaunchOutcome {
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
        LaunchOutcome::NodeAccepted(None)
    );
}

/// A launch whose node has to name the model.
fn lookup_frame() -> SpawnCommand {
    let mut frame = spawn_frame();
    frame.payload.model = Some("auto".into());
    frame.payload.model_lookup = Some(ModelLookup {
        protocol: "ollama".into(),
        api_base: "http://127.0.0.1:9123".into(),
        api_key: None,
    });
    frame
}

#[tokio::test(start_paused = true)]
async fn a_node_answers_with_the_model_it_found() {
    let mut reply = accepted_reply();
    reply["result"]["model"] = json!("found");
    assert_eq!(
        outcome_of(lookup_frame(), Some(reply)).await,
        LaunchOutcome::NodeAccepted(Some("found".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_names_no_model_refuses_with_a_reason() {
    for (code, message, expected) in [
        (
            "model_unavailable",
            "model: auto requires a loaded model",
            "The agent's machine: model: auto requires a loaded model",
        ),
        // Only known reasons are passed on.
        (
            "model_unavailable",
            "a text of the node's own",
            "The agent's machine: model: auto was not answered",
        ),
        // An older node does not know the field.
        (
            "invalid_payload",
            "unknown field `model_lookup`",
            "The agent's machine cannot look up its loaded model yet; update Gobby there or name \
             the model",
        ),
    ] {
        let reply = json!({
            "type": "reply", "v": CONTRACT_VERSION, "request_id": spawn_frame().request_id,
            "ok": false, "error": {"code": code, "message": message, "stage": "none"}
        });
        assert_eq!(
            outcome_of(lookup_frame(), Some(reply)).await,
            LaunchOutcome::NodeRefused(expected.into())
        );
    }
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

/// A native host that answers every launch with `outcome`.
struct ScriptedHost {
    outcome: SpawnOutcome,
    launched: Mutex<Vec<LocalSpawn>>,
}

impl NativeRuntime for ScriptedHost {
    fn launch(&self, spawn: LocalSpawn) -> BoxFut<'_, SpawnOutcome> {
        self.launched.lock().unwrap().push(spawn);
        Box::pin(async { self.outcome.clone() })
    }
}

fn spawner_pane() -> ThemeSource {
    ThemeSource {
        host_epoch: "epoch-E".into(),
        host_terminal_id: "slot-0".into(),
    }
}

async fn native_receipt(
    outcome: SpawnOutcome,
    machine: Uuid,
    deadline: Instant,
) -> (LaunchOutcome, Vec<LocalSpawn>) {
    let frame = spawn_frame();
    let host = ScriptedHost {
        outcome,
        launched: Mutex::default(),
    };
    let argv = ["/fixture/sandbox".to_owned()];
    let env = BTreeMap::from([("FIXTURE_ENV".to_owned(), "literal value".to_owned())]);
    let hub = HUB.to_string();
    let ambient = BTreeMap::from([
        ("HOME".to_owned(), "/fixture/home".to_owned()),
        ("UNRELATED".to_owned(), "stays here".to_owned()),
    ]);
    let receipt = launch_natively(
        &host,
        HUB,
        AdmittedLaunch {
            identity: identity(machine, &frame),
            route: LaunchRoute::Hub(local_request(&frame.payload, &hub, &argv, &env)),
        },
        Surroundings {
            ambient: &ambient,
            theme_from: Some(spawner_pane()),
        },
        deadline,
    )
    .await;
    assert_eq!(receipt.identity, identity(machine, &frame));
    (receipt.outcome, host.launched.into_inner().unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_native_launch_answers_like_the_worker() {
    let payload = spawn_frame().payload;
    let live = SpawnOutcome::Live {
        host_terminal_id: "slot-1".into(),
        host_epoch: "epoch-E".into(),
        pid: 321,
    };

    let (outcome, launched) = native_receipt(live, HUB, Instant::now() + WINDOW).await;

    let LaunchOutcome::HubReply(reply) = outcome else {
        panic!("expected a hub reply, got {outcome:?}");
    };
    assert!(reply.success);
    assert_eq!(reply.run_id, payload.run_id);
    assert_eq!(
        reply.child_session_id.as_deref(),
        Some(payload.session_id.as_str())
    );
    assert_eq!(
        reply.terminal_id.as_deref(),
        Some(payload.terminal_id.as_str())
    );
    assert_eq!(reply.pid, Some(321));
    assert_eq!(
        launched,
        [LocalSpawn {
            terminal_id: payload.terminal_id.parse().unwrap(),
            argv: [
                "/usr/bin/env",
                "-u",
                "CARGO_INCREMENTAL",
                "-u",
                "RUSTC_WRAPPER",
                "-u",
                "SCCACHE_DIR",
                "-u",
                "SCCACHE_SERVER_UDS",
                "--",
                "/fixture/sandbox",
            ]
            .map(String::from)
            .to_vec(),
            cwd: "/fixture/checkout".into(),
            env: BTreeMap::from([
                ("FIXTURE_ENV".into(), "literal value".into()),
                ("HOME".into(), "/fixture/home".into()),
                ("VIRTUAL_ENV".into(), String::new()),
                ("VIRTUAL_ENV_PROMPT".into(), String::new()),
            ]),
            clear_env: true,
            cols: 80,
            rows: 24,
            theme_from: Some(spawner_pane()),
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn a_native_launch_keeps_a_refusal_apart_from_doubt() {
    let refused = SpawnOutcome::Refused("spawn_failed".into());
    let (outcome, launched) = native_receipt(refused, HUB, Instant::now() + WINDOW).await;
    let LaunchOutcome::HubReply(reply) = outcome else {
        panic!("expected a hub reply, got {outcome:?}");
    };
    assert!(!reply.success);
    assert_eq!(reply.error.as_deref(), Some("spawn_failed"));
    assert_eq!(launched.len(), 1);

    let doubt = SpawnOutcome::InDoubt("no answer".into());
    let (outcome, launched) = native_receipt(doubt, HUB, Instant::now() + WINDOW).await;
    assert_eq!(outcome, LaunchOutcome::InDoubt);
    assert_eq!(launched.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_native_launch_out_of_scope_or_time_never_starts() {
    let live = SpawnOutcome::Live {
        host_terminal_id: "slot-1".into(),
        host_epoch: "epoch-E".into(),
        pid: 321,
    };
    for (machine, deadline) in [(NODE, Instant::now() + WINDOW), (HUB, Instant::now())] {
        let (outcome, launched) = native_receipt(live.clone(), machine, deadline).await;
        assert_eq!(outcome, LaunchOutcome::NotDispatched);
        assert!(launched.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_selected_native_host_launches_instead_of_the_worker() {
    let frame = spawn_frame();
    let worker = rig([Answer::Lost]);
    let host = Arc::new(ScriptedHost {
        outcome: SpawnOutcome::Refused("spawn_failed".into()),
        launched: Mutex::default(),
    });
    let native = NativeLaunches::default();
    native.bind(Some(host.clone()));
    let hub = HUB.to_string();
    let argv = ["/fixture/sandbox".to_owned()];
    let env = BTreeMap::new();

    let receipt = route_launch(
        Some((
            &native,
            Surroundings {
                ambient: &BTreeMap::new(),
                theme_from: Some(spawner_pane()),
            },
        )),
        Some(&worker.ops),
        &Registry::default(),
        HUB,
        AdmittedLaunch {
            identity: identity(HUB, &frame),
            route: LaunchRoute::Hub(local_request(&frame.payload, &hub, &argv, &env)),
        },
        Instant::now() + WINDOW,
    )
    .await;

    let LaunchOutcome::HubReply(reply) = receipt.outcome else {
        panic!("expected a hub reply, got {:?}", receipt.outcome);
    };
    assert_eq!(reply.error.as_deref(), Some("spawn_failed"));
    let launched = host.launched.lock().unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].theme_from, Some(spawner_pane()));
    assert!(worker.worker.frames().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_selected_but_unbound_native_host_never_falls_back_to_the_worker() {
    let frame = spawn_frame();
    let worker = rig([Answer::Lost]);
    let hub = HUB.to_string();
    let argv = ["/fixture/sandbox".to_owned()];
    let env = BTreeMap::new();

    let receipt = route_launch(
        Some((
            &NativeLaunches::default(),
            Surroundings {
                ambient: &BTreeMap::new(),
                theme_from: None,
            },
        )),
        Some(&worker.ops),
        &Registry::default(),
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
            outcome: LaunchOutcome::NotDispatched,
        }
    );
    assert!(worker.worker.frames().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_selected_native_host_leaves_other_machines_to_their_node() {
    for bound in [true, false] {
        let frame = spawn_frame();
        let nodes = Registry::default();
        let mut node = connect(&nodes, NODE);
        let worker = rig([]);
        let host = Arc::new(ScriptedHost {
            outcome: SpawnOutcome::Refused("spawn_failed".into()),
            launched: Mutex::default(),
        });
        let native = NativeLaunches::default();
        if bound {
            native.bind(Some(host.clone()));
        }
        let ambient = BTreeMap::new();

        let (receipt, command) = tokio::join!(
            route_launch(
                Some((
                    &native,
                    Surroundings {
                        ambient: &ambient,
                        theme_from: None,
                    },
                )),
                Some(&worker.ops),
                &nodes,
                HUB,
                AdmittedLaunch {
                    identity: identity(NODE, &frame),
                    route: LaunchRoute::Node(Box::new(frame.payload.clone())),
                },
                Instant::now() + WINDOW,
            ),
            async {
                let command = timeout(WINDOW, node.recv()).await.ok().flatten();
                node.resolve(serde_json::from_value::<ReplyFrame>(accepted_reply()).unwrap());
                command
            }
        );

        assert_eq!(command, Some(CommandFrame::Spawn(Box::new(frame.clone()))));
        assert_eq!(receipt.outcome, LaunchOutcome::NodeAccepted(None));
        assert!(host.launched.lock().unwrap().is_empty());
        assert!(worker.worker.frames().is_empty());
    }
}
